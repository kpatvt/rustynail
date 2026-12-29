//! 138P S4: the v3 back end (LuaJIT `lj_asm.c` / `lj_asm_x86.h` in structure): one backward pass over the IR that allocates
//! registers on demand and writes x86-64 machine code backwards into the code buffer.
//!
//! * Exit stubs first (one per snapshot, `mov eax, snapno; jmp exit`), at the end of the buffer behind the shared exit
//!   (saves every allocatable register into the exit area, returns `snapno`); the body grows down in front of them.
//! * The loop: the trace ends with the stores of the writeback snapshot (the slots written in the iteration) and a jump to
//!   the top, whose `SLOAD`s read the stack again (no loop pass in the prototype).
//! * Walk from the last instruction to the first: an instruction that has neither a register nor a spill slot and is no
//!   guard and has no side effect is dead (skipped). `ra_dest` frees the destination register (and stores it to its spill
//!   slot if it has one), the operands get registers (`ra_alloc`, evicting the lowest ref when none is free: the victim is
//!   reloaded from its spill slot behind the instruction). Entering a snapshot's range going backward allocates its entries
//!   (a register or a spill slot each), so that the exit can restore them from the register file or the spill area.
//! * Constants are rematerialised at each use (immediates where x86 takes them).
//!
//! Two ABIs ([`Abi`]):
//!
//! * the test ABI (isolated benchmark and `tests/tr_v3.rs`): `extern "C" fn(base: *mut Value, ea: *mut ExitArea) -> u32` (the exit's
//!   snapshot number); `r14` = base (trace slot 0), `r15` = the exit area of this module;
//! * the trace ABI (140I, [`Asm::assemble_trace`]): the code is an ordinary trace of `tr` (docs/JIT_TRACE.md 140I): entered by a jump
//!   from tier 1 at the loop head with `rbx` = the root frame's register 0 (trace slot 1), `r12` thread, `r13` `CallInfo`, `r14` the
//!   constants, `r15` the budget word (`i32`) with `tr::ExitArea` 8 bytes behind it. Allocatable: `rsi rdi r8-r11 rcx rdx` (the
//!   `V` registers of the shared exit routine but `rax`, which the stubs use) and every XMM. `BUDGET n` is `cmp dword [r15], n; jl;
//!   sub dword [r15], n`, `POLL` tests the poll byte `r15`-relative. One generic stub per snapshot (`trace_id`, `exitno` stored, `jmp`
//!   to the state's shared exit routine, which saves the registers into the area and calls `jit_tr_exit`); the poll's snapshot has a
//!   second stub with `EXIT_POLL`. The exit handler restores from an `ExitSnap` built from the v3 snapshot and [`Asm::loc`].

use super::ir::*;
use super::snap::{snap_ref, snap_slot, Snapper, SNAP_FRAME};
use super::{ix, ixm};
use rn_core::jit_layout as lay;

#[path = "asm_ops.rs"]
mod ops;

/// Register ids: `0..16` GPRs (x86 numbers), `16..32` XMM.
pub type Reg = u8;
pub const RID_NONE: Reg = 0xFF;
const FPR: Reg = 16;
/// Allocatable GPRs of the test ABI: all but rsp, r14 (base), r15 (exit area).
const GPR_MASK: u32 = 0xFFFF & !(1 << 4) & !(1 << 14) & !(1 << 15);
/// Allocatable GPRs of the trace ABI: `rcx rdx rsi rdi r8 r9 r10 r11` (`V6 V8 V0 V1 V2..V5`) and (141L) `rbp` (`V9`: callee-saved, saved by
/// the shared exit routine; the old back end allocates it in every trace, `RAPOL_RBP`).
const TRACE_GPR_MASK: u32 =
    1 << 1 | 1 << 2 | 1 << 5 | 1 << 6 | 1 << 7 | 1 << 8 | 1 << 9 | 1 << 10 | 1 << 11;
/// 141L: the most PHI registers per class (the rest stay for the loop body's other values).
const MAX_PHI_GPR: u32 = 6;
const MAX_PHI_FPR: u32 = 13;
/// The `V` number (index of `tr::ExitArea::gpr`) of an x86 register of the trace ABI (`0xFF`: not saved by the shared routine).
pub const V_OF_X86: [u8; 16] = [
    0xFF, 6, 8, 0xFF, 0xFF, 9, 0, 1, 2, 3, 4, 5, 0xFF, 0xFF, 10, 0xFF,
];
/// Spill slots the trace ABI leaves to the allocator (the extension slot above them counts `+exitstorm`).
const TRACE_NSPILL: u8 = 250;
const STORM_SLOT: i32 = 252;
/// 141L (`budhoist`): the spill slot of the chunk bias (true count = count register + bias).
const BIAS_SLOT: i32 = 251;
/// 141L (`budhoist` / `pollk`): iterations per chunk (the old back end's K, section 63).
const BH_K: i64 = 64;
const FPR_MASK: u32 = 0xFFFF_0000;
/// `kpend` marker: the constant is loaded from the constant pool (141L).
const KPOOL: Reg = 0xFE;
const SPS_NONE: u8 = 0;

/// The exit area the code saves registers to (offsets fixed for the code).
#[repr(C)]
pub struct ExitArea {
    pub gpr: [u64; 16],
    pub xmm: [u64; 16],
    pub spill: [u64; 256],
    pub budget: i64,
    pub poll: u64,
}
const EA_GPR: i32 = 0;
const EA_XMM: i32 = 128;
const EA_SPILL: i32 = 256;
const EA_BUDGET: i32 = 256 + 2048;
const EA_POLL: i32 = EA_BUDGET + 8;

const BUF: usize = 1 << 16;

/// What the trace ABI needs from the runtime.
#[derive(Clone, Copy, Debug)]
pub struct TraceEnv {
    /// `TrId::slot` (stored into `ExitArea.trace_id` by every stub).
    pub trace_id: u32,
    /// The state's shared exit routine (`tr::global_exit`).
    pub shared_exit: u64,
    /// The poll byte relative to `r15` (`None`: addressed by its absolute address `poll_addr`).
    pub poll_disp: Option<i32>,
    pub poll_addr: u64,
    /// `+exitstorm=N`: every guard fails every N-th execution (0: off).
    pub storm: u32,
    /// `ExitArea.exitno` flag of the poll stub (`tr::exit::EXIT_POLL`).
    pub poll_flag: u32,
    /// The entry checks of a trace with inlined frames (TR6a / TR6b), `None` for a frameless one.
    pub room: Option<Room>,
    /// 141L (stage 3): the exit counters (`u32` per snapshot), the exit cells (`usize` per snapshot: the tier-1 landing or an attached side
    /// trace) and the count at which an exit diverts to its generic stub (the handler counts the hot exit); 0 counters: no inline stubs.
    pub counters: u64,
    pub cells: u64,
    pub hot1: i32,
}

thread_local! {
    /// 141L: the inline stubs of this thread set by [`set_inline_stubs`] (0xFF: the environment's).
    static ISTUB_SET: std::cell::Cell<u8> = const { std::cell::Cell::new(0xFF) };
}

/// 141L (stage 3): `RUSTYNAIL_JIT_V3_ISTUB` (read once): 0 = every exit of a v3 trace through its generic stub and the handler, else inline
/// stubs for the frameless snapshots (the default).
pub fn inline_stubs_on() -> bool {
    static K: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let o = ISTUB_SET.with(std::cell::Cell::get);
    if o != 0xFF {
        return o != 0;
    }
    *K.get_or_init(|| std::env::var("RUSTYNAIL_JIT_V3_ISTUB").as_deref() != Ok("0"))
}

thread_local! {
    static BH_SET: std::cell::Cell<u8> = const { std::cell::Cell::new(0xFF) };
}

/// 141L: `RUSTYNAIL_JIT_V3_BH` (read once): 0 = the per-iteration `POLL` / `BUDGET` in v3 loops, else the chunked form (the default).
pub fn bh_on() -> bool {
    static K: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let o = BH_SET.with(std::cell::Cell::get);
    if o != 0xFF {
        return o != 0;
    }
    *K.get_or_init(|| std::env::var("RUSTYNAIL_JIT_V3_BH").as_deref() != Ok("0"))
}

/// (tests) the chunked budget of this thread (`None`: the environment's).
pub fn set_bh(on: Option<bool>) {
    BH_SET.with(|c| c.set(on.map_or(0xFF, u8::from)));
}

/// (tests) the inline stubs of this thread (`None`: the environment's).
pub fn set_inline_stubs(on: Option<bool>) {
    ISTUB_SET.with(|c| c.set(on.map_or(0xFF, u8::from)));
}

/// 141L (stage 3): what an inline exit stub of a snapshot needs besides the allocation: the budget refund and whether it gets one (frameless).
#[derive(Clone, Copy, Debug, Default)]
pub struct StubInfo {
    pub refund: i32,
    pub inline: bool,
}

/// TR6a / TR6b of a trace with inlined frames (docs/JIT_TRACE.md 140I): an entry block in front of the loop's top checks the stack room
/// (`ci.func + 1 + extent < thread.stack_size`) and `depth` spare `CallInfo` nodes behind `ci`; a missing node is repaired by `repair`
/// (`cache::jit_tr_ci_spare_root(thread, ci, depth, 0)`, K4), a failure continues in tier 1 at the head's pre-count label `pcl`.
#[derive(Clone, Copy, Debug)]
pub struct Room {
    pub extent: i32,
    pub depth: u32,
    pub pcl: u64,
    pub repair: u64,
}

/// Register and memory conventions of the code (see the module docs).
#[derive(Clone, Copy, Debug)]
struct Abi {
    base: Reg,
    ea: Reg,
    spill: i32,
    budget: i32,
    /// Byte offset of trace slot `s` is `(s + slot_bias) * 16`.
    slot_bias: i32,
    gmask: u32,
    nspill: u8,
    trace: Option<TraceEnv>,
}

const TEST_ABI: Abi = Abi {
    base: 14,
    ea: 15,
    spill: EA_SPILL,
    budget: EA_BUDGET,
    slot_bias: 0,
    gmask: GPR_MASK,
    nspill: 255,
    trace: None,
};

/// Lua tag byte of a v3 type (the value's `tagw` low byte).
pub fn tag_of(t: u8) -> u8 {
    use rn_core::value::*;
    match t & T_MASK {
        T_NIL => LUA_VNIL,
        T_FALSE => LUA_VFALSE,
        T_TRUE => LUA_VTRUE,
        T_INT => LUA_VNUMINT,
        T_NUM => LUA_VNUMFLT,
        T_STR => ctb(LUA_VSHRSTR),
        T_TAB => ctb(LUA_VTABLE),
        T_LFN => ctb(LUA_VLCL),
        T_CFN => LUA_VLCF,
        T_UDATA => ctb(LUA_VUSERDATA),
        T_THREAD => ctb(LUA_VTHREAD),
        T_LUD => LUA_VLIGHTUSERDATA,
        _ => 0xFF,
    }
}

#[inline(always)]
fn is_fpr_t(t: u8) -> bool {
    t & T_MASK == T_NUM
}

/// x86 condition codes.
const CC_E: u8 = 0x4;
const CC_NE: u8 = 0x5;
const CC_B: u8 = 0x2;
const CC_L: u8 = 0xC;

/// Why assembly stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AsmErr {
    Nyi(u8),
    Full,
}

pub struct Asm {
    buf: Box<[u8]>,
    /// Write position (bytes are written below it).
    mcp: usize,
    /// Per instruction (index `ref - BIAS`): register, spill slot (`SPS_NONE` = none, else slot + 1).
    reg: Box<[u8]>,
    spill: Box<[u8]>,
    /// The ref holding each register (0 = free).
    owner: [u16; 32],
    free: u32,
    nspill: u8,
    stub: Box<[u32]>,
    exit_pos: usize,
    /// Position of the loop-back jump's rel32 (patched at the end).
    loop_patch: usize,
    pub err: Option<AsmErr>,
    /// Registers chosen for the instruction being assembled.
    tmp: u32,
    /// Constant loads to write in front of the instruction: (register, GPR scratch of an FPR constant, bits).
    kpend: [(Reg, Reg, u64); 4],
    nkp: usize,
    /// Start of the code (after the pass).
    pub start: usize,
    pub end: usize,
    abi: Abi,
    /// Trace ABI: the poll stub (snapshot 0 with `EXIT_POLL`) and the `+exitstorm` trampolines.
    poll_stub: usize,
    storm: Box<[u32]>,
    /// Trace ABI: the snapshot of each guard's exit is known per instruction (for the site classes of the exits).
    pub guard_snap: Box<[u16]>,
    /// 141C: the trace is straight (no loop): it ends with the always-taken exit of its last snapshot, or (`link` != 0) with the stores of
    /// that snapshot and a jump through the cell at `link` (a side trace's link to a traced head).
    pub straight: bool,
    pub link: u64,
    /// 141L: registers reserved for the loop's PHIs (never picked or evicted for anything else; see `pass_loop`).
    pinned: u32,
    /// 141L: per ref: the PHI register of a PHI's left value (`RID_NONE` else); the left value a shared PHI right hands its register to (0
    /// else); live-in marks of the loop body.
    preg: Box<[u8]>,
    hand: Box<[u16]>,
    lmark: Box<[u8]>,
    /// 141L: per PHI left value: the last body ref reading it (1: none yet), its right value.
    plast: Box<[u32]>,
    pright: Box<[u32]>,
    /// 141L: the pre-roll values the loop body reads (operands, snapshot entries) and their register at the loop's end.
    livein: Box<[u16]>,
    endreg: Box<[u8]>,
    nlivein: usize,
    /// 141L: the snapshot of the instruction being assembled, the loop snapshot (the `LOOP`'s) and its poll stub.
    cur: u32,
    /// 141L: the entries of `cur` still need their locations (allocated at the range's last guard: only guards read a snapshot).
    snap_pend: bool,
    loopsnap: u32,
    poll_stub_loop: usize,
    /// 141L: position of each float constant in the constant pool at the code's end (index `BIAS - ref`; 0 = not in the pool): float
    /// operands are RIP-relative memory operands, not `mov r64, imm64` + `movq`.
    kpos: Box<[u32]>,
    /// 143I: per register, the spill slot (1-based, 0: none yet) where a call saves a PHI register live across it (`ops::call`).
    pin_slot: [u8; 32],
    /// 141L: the budget stubs (refund the charge, then the snapshot's stub) of snapshot 0 and of the loop snapshot.
    bstub: [usize; 2],
    /// 141L (stage 3): per snapshot, an inline stub is wanted; the guard jumps to the current snapshot's generic stub (`cur_gstub`) recorded
    /// as `(position of the jcc, snapshot)` to be pointed at the inline stub after the pass; the entry's offset in the code.
    istub: Box<[bool]>,
    gpatch: Vec<(u32, u16)>,
    /// 141L: the fused loop tail's `jae top` (its position; 0: the back edge is the plain `jmp` at `loop_patch`).
    tail_patch: usize,
    /// 141L (`budhoist`): the chunked budget and poll of the loop: the count register, the budget charge per iteration, the first snapshot whose
    /// exits need the fix-up (`budget += cnt * n; cnt += bias`), and the chunk end's `jmp setup` to patch (0: not applied).
    bh: Option<(Reg, i32)>,
    bh_k0: u32,
    bh_refill: usize,
    cur_gstub: usize,
    pub entry_off: usize,
    /// 141L: inline stubs assembled by the last `assemble_trace`.
    pub n_inline: u32,
    /// 143F: the cold tag checks of the `ALOADF`s (written in front of the code after the pass).
    fcold: Vec<FCold>,
}

/// 143F: the cold block of one `ALOADF` (see [`Asm::farr_cold`]): the `jp`'s rel32 field, the position to return to, the tag's address
/// (`[base + index + disp]`, `index` `RID_NONE` for a constant index) and the exit.
#[derive(Clone, Copy, Debug)]
struct FCold {
    jp: u32,
    back: u32,
    base: Reg,
    index: Reg,
    disp: i32,
    snap: u16,
    stub: u32,
}

impl Default for Asm {
    fn default() -> Self {
        Self::new()
    }
}

impl Asm {
    pub fn new() -> Asm {
        Asm {
            buf: vec![0u8; BUF].into_boxed_slice(),
            mcp: BUF,
            reg: vec![RID_NONE; MAX_INS as usize + 2].into_boxed_slice(),
            spill: vec![SPS_NONE; MAX_INS as usize + 2].into_boxed_slice(),
            owner: [0; 32],
            free: GPR_MASK | FPR_MASK,
            nspill: 0,
            stub: vec![0; super::snap::MAX_SNAPS as usize].into_boxed_slice(),
            exit_pos: 0,
            loop_patch: 0,
            err: None,
            tmp: 0,
            kpend: [(0, 0, 0); 4],
            nkp: 0,
            start: BUF,
            end: BUF,
            abi: TEST_ABI,
            poll_stub: 0,
            storm: vec![0; super::snap::MAX_SNAPS as usize].into_boxed_slice(),
            guard_snap: vec![0; MAX_INS as usize + 2].into_boxed_slice(),
            straight: false,
            link: 0,
            pinned: 0,
            preg: vec![RID_NONE; 2 * MAX_INS as usize + 2].into_boxed_slice(),
            hand: vec![0; 2 * MAX_INS as usize + 2].into_boxed_slice(),
            lmark: vec![0; 2 * MAX_INS as usize + 2].into_boxed_slice(),
            plast: vec![0; 2 * MAX_INS as usize + 2].into_boxed_slice(),
            pright: vec![0; 2 * MAX_INS as usize + 2].into_boxed_slice(),
            livein: vec![0; 2 * MAX_INS as usize + 2].into_boxed_slice(),
            endreg: vec![RID_NONE; 2 * MAX_INS as usize + 2].into_boxed_slice(),
            nlivein: 0,
            cur: 0,
            snap_pend: false,
            loopsnap: 0,
            poll_stub_loop: 0,
            kpos: vec![0; MAX_K as usize + 2].into_boxed_slice(),
            pin_slot: [0; 32],
            bstub: [0; 2],
            istub: vec![false; super::snap::MAX_SNAPS as usize].into_boxed_slice(),
            gpatch: Vec::with_capacity(512),
            tail_patch: 0,
            bh: None,
            bh_k0: u32::MAX,
            bh_refill: 0,
            cur_gstub: usize::MAX,
            entry_off: 0,
            n_inline: 0,
            fcold: Vec::with_capacity(64),
        }
    }

    /// The machine code of the last assembly.
    pub fn code(&self) -> &[u8] {
        &self.buf[self.start..self.end]
    }

    // ---- the backward byte writer and the encoders ----

    #[inline(always)]
    fn put(&mut self, b: &[u8]) {
        let n = b.len();
        debug_assert!(self.mcp >= n + 16);
        self.mcp -= n;
        // SAFETY: `mcp` stays inside the buffer: the pass checks for room before each instruction (debug-asserted here).
        unsafe {
            std::ptr::copy_nonoverlapping(b.as_ptr(), self.buf.as_mut_ptr().add(self.mcp), n)
        };
    }

    /// REX + opcode bytes + ModRM for `reg` and the memory operand `[base + disp]`.
    #[inline(always)]
    fn op_rm(&mut self, pre: u8, w: bool, opc: &[u8], reg: Reg, base: Reg, disp: i32) {
        let mut b = [0u8; 16];
        let mut n = 0;
        if pre != 0 {
            b[n] = pre;
            n += 1;
        }
        let rex = 0x40 | (w as u8) << 3 | (reg >> 3 & 1) << 2 | (base >> 3 & 1);
        if rex != 0x40 {
            b[n] = rex;
            n += 1;
        }
        for &o in opc {
            b[n] = o;
            n += 1;
        }
        let r = (reg & 7) << 3;
        let bb = base & 7;
        if disp == 0 && bb != 5 {
            b[n] = r | bb;
            n += 1;
            if bb == 4 {
                b[n] = 0x24;
                n += 1;
            }
        } else if disp as i8 as i32 == disp {
            b[n] = 0x40 | r | bb;
            n += 1;
            if bb == 4 {
                b[n] = 0x24;
                n += 1;
            }
            b[n] = disp as u8;
            n += 1;
        } else {
            b[n] = 0x80 | r | bb;
            n += 1;
            if bb == 4 {
                b[n] = 0x24;
                n += 1;
            }
            b[n..n + 4].copy_from_slice(&disp.to_le_bytes());
            n += 4;
        }
        self.put(&b[..n]);
    }

    /// REX + opcode bytes + ModRM + SIB for `reg` and `[base + index * scale + disp]` (always with a displacement byte or word, so
    /// that `rbp` / `r13` need no special case; `index` is never `rsp`).
    #[inline(always)]
    fn op_sib(
        &mut self,
        pre: u8,
        w: bool,
        opc: &[u8],
        reg: Reg,
        base: Reg,
        index: Reg,
        scale: u8,
        disp: i32,
    ) {
        let mut b = [0u8; 16];
        let mut n = 0;
        if pre != 0 {
            b[n] = pre;
            n += 1;
        }
        let rex =
            0x40 | (w as u8) << 3 | (reg >> 3 & 1) << 2 | (index >> 3 & 1) << 1 | (base >> 3 & 1);
        if rex != 0x40 {
            b[n] = rex;
            n += 1;
        }
        for &o in opc {
            b[n] = o;
            n += 1;
        }
        let ss = match scale {
            1 => 0,
            2 => 1,
            4 => 2,
            _ => 3,
        };
        let short = disp as i8 as i32 == disp;
        b[n] = if short { 0x40 } else { 0x80 } | (reg & 7) << 3 | 4;
        b[n + 1] = ss << 6 | (index & 7) << 3 | (base & 7);
        n += 2;
        if short {
            b[n] = disp as u8;
            n += 1;
        } else {
            b[n..n + 4].copy_from_slice(&disp.to_le_bytes());
            n += 4;
        }
        self.put(&b[..n]);
    }

    /// REX + opcode + ModRM register-direct.
    #[inline(always)]
    fn op_rr(&mut self, pre: u8, w: bool, opc: &[u8], reg: Reg, rm: Reg) {
        let mut b = [0u8; 8];
        let mut n = 0;
        if pre != 0 {
            b[n] = pre;
            n += 1;
        }
        let rex = 0x40 | (w as u8) << 3 | (reg >> 3 & 1) << 2 | (rm >> 3 & 1);
        if rex != 0x40 {
            b[n] = rex;
            n += 1;
        }
        for &o in opc {
            b[n] = o;
            n += 1;
        }
        b[n] = 0xC0 | (reg & 7) << 3 | (rm & 7);
        n += 1;
        self.put(&b[..n]);
    }

    /// 141L: REX + opcode + ModRM `[rip + disp32]` addressing the byte at buffer position `target` (the displacement counts from the
    /// end of this instruction, which is the write position before it is written).
    fn op_rip(&mut self, pre: u8, w: bool, opc: &[u8], reg: Reg, target: usize) {
        let disp = (target as i64 - self.mcp as i64) as i32;
        let mut b = [0u8; 12];
        let mut n = 0;
        if pre != 0 {
            b[n] = pre;
            n += 1;
        }
        let rex = 0x40 | (w as u8) << 3 | (reg >> 3 & 1) << 2;
        if rex != 0x40 {
            b[n] = rex;
            n += 1;
        }
        for &o in opc {
            b[n] = o;
            n += 1;
        }
        b[n] = (reg & 7) << 3 | 5;
        b[n + 1..n + 5].copy_from_slice(&disp.to_le_bytes());
        n += 5;
        self.put(&b[..n]);
    }

    /// 141L: the float constants of the IR at the end of the buffer (written first: the code grows down in front of them).
    fn kpool(&mut self, ir: &Ir) {
        let mut r = ir.nk;
        while r < BIAS {
            let k = ir.at(r);
            let i = (BIAS - r) as usize;
            if k.o == KNUM {
                self.put(&ir.kval(r).to_le_bytes());
                *ixm!(self.kpos, i) = self.mcp as u32;
            } else {
                *ixm!(self.kpos, i) = 0;
            }
            r += 1;
        }
    }

    fn mov_rm(&mut self, r: Reg, base: Reg, disp: i32) {
        if r >= FPR {
            self.op_rm(0xF2, false, &[0x0F, 0x10], r - FPR, base, disp);
        } else {
            self.op_rm(0, true, &[0x8B], r, base, disp);
        }
    }
    fn mov_mr(&mut self, base: Reg, disp: i32, r: Reg) {
        if r >= FPR {
            self.op_rm(0xF2, false, &[0x0F, 0x11], r - FPR, base, disp);
        } else {
            self.op_rm(0, true, &[0x89], r, base, disp);
        }
    }
    fn movzx8_rm(&mut self, r: Reg, base: Reg, disp: i32) {
        self.op_rm(0, false, &[0x0F, 0xB6], r, base, disp);
    }
    fn mov_rr(&mut self, d: Reg, s: Reg) {
        if d == s {
            return;
        }
        match (d >= FPR, s >= FPR) {
            (true, true) => self.op_rr(0, false, &[0x0F, 0x28], d - FPR, s - FPR),
            (false, false) => self.op_rr(0, true, &[0x8B], d, s),
            (true, false) => self.op_rr(0x66, true, &[0x0F, 0x6E], d - FPR, s),
            (false, true) => self.op_rr(0x66, true, &[0x0F, 0x7E], s - FPR, d),
        }
    }
    fn mov_ri(&mut self, r: Reg, k: u64) {
        if k <= u32::MAX as u64 {
            let mut b = [0u8; 6];
            let mut n = 0;
            if r >= 8 {
                b[0] = 0x41;
                n = 1;
            }
            b[n] = 0xB8 + (r & 7);
            b[n + 1..n + 5].copy_from_slice(&(k as u32).to_le_bytes());
            self.put(&b[..n + 5]);
        } else {
            let mut b = [0u8; 10];
            b[0] = 0x48 | (r >> 3 & 1);
            b[1] = 0xB8 + (r & 7);
            b[2..10].copy_from_slice(&k.to_le_bytes());
            self.put(&b);
        }
    }
    /// `op r, imm32` (`ext`: add 0, sub 5, cmp 7).
    fn alu_ri(&mut self, ext: u8, r: Reg, k: i32) {
        let mut b = [0u8; 8];
        b[0] = 0x48 | (r >> 3 & 1);
        if k as i8 as i32 == k {
            b[1] = 0x83;
            b[2] = 0xC0 | ext << 3 | (r & 7);
            b[3] = k as u8;
            self.put(&b[..4]);
        } else {
            b[1] = 0x81;
            b[2] = 0xC0 | ext << 3 | (r & 7);
            b[3..7].copy_from_slice(&k.to_le_bytes());
            self.put(&b[..7]);
        }
    }
    /// `op qword [base+disp], imm32`.
    fn alu_mi(&mut self, ext: u8, base: Reg, disp: i32, k: i32) {
        let mut b = [0u8; 4];
        b[..4].copy_from_slice(&k.to_le_bytes());
        self.put(&b);
        self.op_rm(0, true, &[0x81], ext, base, disp);
    }
    /// `op [base+disp], imm32` with a 64-bit (`w`) or 32-bit operand.
    fn alu_mi_w(&mut self, w: bool, ext: u8, base: Reg, disp: i32, k: i32) {
        self.put(&k.to_le_bytes());
        self.op_rm(0, w, &[0x81], ext, base, disp);
    }
    /// `mov dword [base+disp], imm32`.
    fn mov_mi32d(&mut self, base: Reg, disp: i32, k: i32) {
        self.put(&k.to_le_bytes());
        self.op_rm(0, false, &[0xC7], 0, base, disp);
    }
    fn cmp_mi8(&mut self, base: Reg, disp: i32, k: u8) {
        self.put(&[k]);
        self.op_rm(0, false, &[0x80], 7, base, disp);
    }
    fn cmp_mi32(&mut self, base: Reg, disp: i32, k: i32) {
        self.put(&k.to_le_bytes());
        self.op_rm(0, false, &[0x81], 7, base, disp);
    }
    fn mov_mi32(&mut self, base: Reg, disp: i32, k: i32) {
        self.put(&k.to_le_bytes());
        self.op_rm(0, true, &[0xC7], 0, base, disp);
    }
    fn jcc(&mut self, cc: u8, target: usize) {
        let rel = target as i64 - self.mcp as i64;
        let mut b = [0x0F, 0x80 | cc, 0, 0, 0, 0];
        b[2..6].copy_from_slice(&(rel as i32).to_le_bytes());
        self.put(&b);
        if target == self.cur_gstub && (ix!(self.istub, self.cur) || self.cur >= self.bh_k0) {
            // (141L: a guard's exit: pointed at the snapshot's inline stub after the pass)
            self.gpatch.push((self.mcp as u32 + 2, self.cur as u16));
        }
    }
    fn jmp(&mut self, target: usize) {
        let rel = target as i64 - self.mcp as i64;
        let mut b = [0xE9, 0, 0, 0, 0];
        b[1..5].copy_from_slice(&(rel as i32).to_le_bytes());
        self.put(&b);
    }

    // ---- register allocation ----
    //
    // Per instruction, every register choice (destination, operands, scratch registers, constants) is made before any byte
    // of the instruction is written, because the bytes are written backwards: a reload of an evicted value (written at the
    // choice) then lands behind the instruction in execution order, and constant loads (`kpend`, written by `flush_k` after
    // the instruction) land in front of it. `tmp` keeps the registers chosen for this instruction out of later choices.

    #[inline(always)]
    fn ri(r: u32) -> usize {
        (r - BIAS) as usize
    }

    /// A free register of `class` outside `excl` and this instruction's choices, evicting the lowest ref if none is free.
    #[inline(always)]
    fn pick(&mut self, class: u32, excl: u32) -> Reg {
        let f = self.free & class & !excl & !self.tmp & !self.pinned;
        let g = if f != 0 {
            f.trailing_zeros() as Reg
        } else {
            self.evict(class & !excl & !self.tmp & !self.pinned)
        };
        self.tmp |= 1 << g;
        g
    }

    #[inline(never)]
    fn evict(&mut self, class: u32) -> Reg {
        let mut best = RID_NONE;
        let mut bref = u32::MAX;
        let mut m = class & !self.free;
        while m != 0 {
            let r = m.trailing_zeros() as Reg;
            m &= m - 1;
            let o = self.owner[r as usize] as u32;
            if o != 0 && o < bref {
                bref = o;
                best = r;
            }
        }
        if best == RID_NONE {
            self.err = Some(AsmErr::Full);
            return if class & FPR_MASK != 0 { FPR } else { 0 };
        }
        // the victim lives in its spill slot from its definition on; reload it here for its later uses
        let s = self.spill_slot(bref);
        self.mov_rm(best, self.abi.ea, self.abi.spill + 8 * (s as i32 - 1));
        *ixm!(self.reg, Self::ri(bref)) = RID_NONE;
        self.free |= 1 << best;
        self.owner[best as usize] = 0;
        best
    }

    #[inline(always)]
    fn spill_slot(&mut self, r: u32) -> u8 {
        let s = ix!(self.spill, Self::ri(r));
        if s != SPS_NONE {
            return s;
        }
        if self.nspill == self.abi.nspill {
            self.err = Some(AsmErr::Full);
            return 1;
        }
        self.nspill += 1;
        *ixm!(self.spill, Self::ri(r)) = self.nspill;
        self.nspill
    }

    #[inline(always)]
    fn take(&mut self, r: u32, g: Reg) {
        *ixm!(self.reg, Self::ri(r)) = g;
        self.free &= !(1 << g);
        self.owner[g as usize] = r as u16;
        self.tmp |= 1 << g;
    }

    #[inline(always)]
    fn class_of(&self, ir: &Ir, r: u32) -> u32 {
        if is_fpr_t(ir.at(r).t) {
            FPR_MASK
        } else {
            self.abi.gmask
        }
    }

    /// Byte offset of trace slot `s` from the base register.
    #[inline(always)]
    fn slot_off(&self, s: u32) -> i32 {
        (s as i32 + self.abi.slot_bias) * lay::value::SIZE as i32
    }

    /// The register of operand `r`: an instruction's (allocated if it has none) or a constant's (loaded in front of the
    /// instruction by `flush_k`).
    #[inline(always)]
    fn opreg(&mut self, ir: &Ir, r: u32, excl: u32) -> Reg {
        if is_k(r) {
            let class = self.class_of(ir, r);
            let g = self.pick(class, excl);
            let kp = ix!(self.kpos, BIAS - r) as u64;
            let (t, v) = if g >= FPR && kp != 0 {
                // (141L: a load from the constant pool)
                (KPOOL, kp)
            } else if g >= FPR {
                (self.pick(self.abi.gmask, excl), self.kbits(ir, r))
            } else {
                (RID_NONE, self.kbits(ir, r))
            };
            self.kpend[self.nkp] = (g, t, v);
            self.nkp += 1;
            return g;
        }
        let g = ix!(self.reg, Self::ri(r));
        if g != RID_NONE {
            self.tmp |= 1 << g;
            return g;
        }
        let g = self.pick(self.class_of(ir, r), excl);
        self.take(r, g);
        g
    }

    /// Writes the pending constant loads (in front of the instruction just written).
    #[inline(always)]
    fn flush_k(&mut self) {
        while self.nkp > 0 {
            self.nkp -= 1;
            let (g, t, v) = self.kpend[self.nkp];
            if t == KPOOL {
                self.op_rip(0xF2, false, &[0x0F, 0x10], g - FPR, v as usize); // movsd g, [rip + k]
            } else if g >= FPR {
                self.mov_rr(g, t);
                self.mov_ri(t, v);
            } else {
                self.mov_ri(g, v);
            }
        }
    }

    /// The destination register of `r` at its definition: freed (the value is born here; a store to its spill slot is written
    /// behind the definition). `RID_NONE` when the value is unused.
    #[inline(always)]
    fn ra_dest(&mut self, ir: &Ir, r: u32) -> Reg {
        let mut g = ix!(self.reg, Self::ri(r));
        let s = ix!(self.spill, Self::ri(r));
        if g == RID_NONE {
            if s == SPS_NONE {
                return RID_NONE;
            }
            g = self.pick(self.class_of(ir, r), 0);
        } else {
            self.free |= 1 << g;
            self.owner[g as usize] = 0;
            self.tmp |= 1 << g;
            if ix!(self.preg, Self::ri(r)) == g {
                // (141L: a PHI's left value is born here: its register is no longer reserved)
                self.pinned &= !(1 << g);
            }
        }
        if s != SPS_NONE && !crate::tr::mutants::active("v3_spill_store_skip") {
            self.mov_mr(self.abi.ea, self.abi.spill + 8 * (s as i32 - 1), g);
        }
        g
    }

    /// Entering snapshot `k`'s range (going backward): every entry gets a register or a spill slot.
    fn snap_alloc(&mut self, ir: &Ir, sn: &Snapper, k: u32) {
        for &e in sn.entries(k) {
            let r = snap_ref(e);
            if is_k(r) || r == REF_BASE {
                continue;
            }
            let i = Self::ri(r);
            if ix!(self.reg, i) != RID_NONE
                || ix!(self.spill, i) != SPS_NONE
                || ix!(self.preg, i) != RID_NONE
            {
                // (141L: a PHI's left value lives in its PHI register wherever a guard can read it)
                continue;
            }
            let f = self.free & self.class_of(ir, r) & !self.pinned;
            if f != 0 {
                let g = f.trailing_zeros() as Reg;
                *ixm!(self.reg, i) = g;
                self.free &= !(1 << g);
                self.owner[g as usize] = r as u16;
            } else {
                self.spill_slot(r);
            }
        }
    }

    pub fn kbits(&self, ir: &Ir, r: u32) -> u64 {
        let k = ir.at(r);
        match k.o {
            KINT => ir.kint_val(r) as i64 as u64,
            KNUM | KGC | KPTR => ir.kval(r),
            _ => 0,
        }
    }

    // ---- the pass ----

    /// Assembles the trace in `ir` with the snapshots `sn` for the test ABI; the last snapshot is the loop's writeback. Returns the
    /// code size.
    pub fn assemble(&mut self, ir: &Ir, sn: &Snapper) -> Result<usize, AsmErr> {
        self.abi = TEST_ABI;
        self.reset(ir);
        self.kpool(ir);
        self.istub.fill(false);
        // the shared exit: save the allocatable registers (rax: by the stub), pop the callee-saved ones, return eax
        self.put(&[0xC3]);
        self.put(&[0x41, 0x5F, 0x41, 0x5E, 0x41, 0x5D, 0x41, 0x5C, 0x5D, 0x5B]);
        for x in 0..16u8 {
            self.mov_mr(15, EA_XMM + 8 * x as i32, FPR + x);
        }
        for g in 1..16u8 {
            if GPR_MASK & (1 << g) != 0 {
                self.mov_mr(15, EA_GPR + 8 * g as i32, g);
            }
        }
        self.exit_pos = self.mcp;
        for k in (0..sn.nsnap).rev() {
            // stub k: save rax, the snapshot number in eax, jump to the shared exit
            self.jmp(self.exit_pos);
            self.mov_ri(0, u64::from(k));
            self.mov_mr(15, EA_GPR, 0);
            *ixm!(self.stub, k) = self.mcp as u32;
        }
        self.pass(ir, sn)?;
        // the prologue (push the callee-saved registers, base and exit area)
        self.put(&[0x49, 0x89, 0xFE, 0x49, 0x89, 0xF7]); // mov r14, rdi; mov r15, rsi
        self.put(&[0x53, 0x55, 0x41, 0x54, 0x41, 0x55, 0x41, 0x56, 0x41, 0x57]);
        self.start = self.mcp;
        Ok(self.end - self.start)
    }

    /// 140I: assembles the trace for the trace ABI (module docs): the code starts with the loop's top (the entry from tier 1).
    /// Returns the code size; the entry is at offset 0 of [`Asm::code`].
    pub fn assemble_trace(
        &mut self,
        ir: &Ir,
        sn: &Snapper,
        env: TraceEnv,
        stubs: &[StubInfo],
    ) -> Result<usize, AsmErr> {
        use crate::tr::exit_area as xa;
        let fr = xa::FROM_R15;
        self.abi = Abi {
            base: 3,
            ea: 15,
            spill: fr + xa::SPILL as i32,
            budget: 0,
            slot_bias: -1,
            gmask: TRACE_GPR_MASK,
            nspill: TRACE_NSPILL,
            trace: Some(env),
        };
        self.reset(ir);
        self.kpool(ir);
        // (141L stage 3) the snapshots that get an inline stub: frameless, when the counters and cells are given (the pre-roll's too:
        // measured, limiting the stubs to the loop body saves ~2k compile instructions per trace and costs spectral_norm 25M at run time)
        for k in 0..sn.nsnap {
            *ixm!(self.istub, k) = env.counters != 0
                && ix!(sn.snaps, k).nframes == 0
                && stubs.get(k as usize).is_some_and(|x| x.inline);
        }
        // the cold part of the entry checks: the failure (tier 1 at the head) and the repair of the spare `CallInfo` nodes
        let mut room_fail = 0;
        let mut room_rep = 0;
        let mut rep_patch = 0;
        if let Some(rm) = env.room {
            self.put(&[0xFF, 0xE0]); // jmp rax
            if rm.pcl != 0 {
                self.mov_ri(0, rm.pcl);
            } else {
                // 141C (a side trace): the failure is the exit of snapshot 0 (the state at the start, uncharged)
                self.mov_ri(0, env.shared_exit);
                self.mov_mi32d(15, fr + xa::EXITNO as i32, 0);
                self.mov_mi32d(15, fr + xa::TRACE_ID as i32, env.trace_id as i32);
            }
            room_fail = self.mcp;
            self.put(&[0xE9, 0, 0, 0, 0]); // jmp entry (patched)
            rep_patch = self.mcp;
            self.jcc(CC_E, room_fail);
            self.put(&[0x85, 0xC0]); // test eax, eax
            self.put(&[0xFF, 0xD0]); // call rax
            self.mov_ri(0, rm.repair);
            self.put(&[0x31, 0xC9]); // xor ecx, ecx
            self.mov_ri(2, u64::from(rm.depth));
            self.op_rr(0, true, &[0x8B], 6, 13); // mov rsi, r13
            self.op_rr(0, true, &[0x8B], 7, 12); // mov rdi, r12
            room_rep = self.mcp;
        }
        // one generic stub per snapshot (and the poll stub): `trace_id` and `exitno` into the area, `jmp` to the shared routine
        let stub_of = |me: &mut Asm, exitno: u32| -> usize {
            me.put(&[0xFF, 0xE0]); // jmp rax
            me.mov_ri(0, env.shared_exit);
            me.mov_mi32d(15, fr + xa::EXITNO as i32, exitno as i32);
            me.mov_mi32d(15, fr + xa::TRACE_ID as i32, env.trace_id as i32);
            me.mcp
        };
        self.poll_stub = stub_of(self, env.poll_flag);
        if super::loop_::loop_ref(ir) != 0 {
            // (141L: the loop body's poll exits with the loop snapshot)
            let ls = Self::find_loopsnap(ir, sn);
            self.poll_stub_loop = stub_of(self, env.poll_flag | ls);
        }
        for k in (0..sn.nsnap).rev() {
            let at = stub_of(self, k);
            *ixm!(self.stub, k) = at as u32;
        }
        // (141L) the budget stubs: the charge was made (`sub` first), refund it, then the snapshot's stub
        let ls = if super::loop_::loop_ref(ir) != 0 {
            Self::find_loopsnap(ir, sn)
        } else {
            0
        };
        for (bi, k) in [0, ls].into_iter().enumerate() {
            let mut n = 0;
            let mut r = REF_FIRST;
            while r < ir.nins {
                if ir.at(r).o == BUDGET {
                    n = ir.at(r).op1 as i32;
                    if k == 0 {
                        break;
                    }
                }
                r += 1;
            }
            self.jmp(ix!(self.stub, k) as usize);
            self.alu_mi_w(false, 0, 15, 0, n);
            self.bstub[bi] = self.mcp;
        }
        if env.storm != 0 {
            // `+exitstorm`: the trampoline of snapshot k resets the counter and takes the exit
            for k in (0..sn.nsnap).rev() {
                self.jmp(ix!(self.stub, k) as usize);
                self.mov_mi32(15, self.abi.spill + 8 * STORM_SLOT, env.storm as i32);
                *ixm!(self.storm, k) = self.mcp as u32;
            }
        }
        self.pass(ir, sn)?;
        self.cur_gstub = usize::MAX;
        if let Some(rm) = env.room {
            use rn_core::jit_hooks::thread as thr;
            use rn_core::jit_layout::callinfo as cil;
            // TR6b: `depth` spare nodes behind `ci` (rax walks the list)
            // (MUTANT `v3_room_ci_skip`: no TR6b check: an exit of an inlined frame finds no spare `CallInfo`)
            let nci = if crate::tr::mutants::active("v3_room_ci_skip") {
                0
            } else {
                rm.depth
            };
            for _ in 0..nci {
                self.jcc(CC_E, room_rep);
                self.put(&[0x48, 0x85, 0xC0]); // test rax, rax
                self.mov_rm(0, 0, cil::NEXT as i32);
            }
            self.op_rr(0, true, &[0x8B], 0, 13); // mov rax, r13
                                                 // TR6a: `thread.stack_size <= ci.func + 1 + extent` fails
            self.jcc(0xE, room_fail); // jle
            self.op_rm(0, true, &[0x39], 0, 12, thr::STACK_SIZE as i32); // cmp [r12 + stack_size], rax
            self.alu_ri(0, 0, rm.extent + 1);
            self.mov_rm(0, 13, cil::FUNC as i32);
            let entry = self.mcp;
            let rel = entry as i64 - rep_patch as i64 - 5;
            self.buf[rep_patch + 1..rep_patch + 5].copy_from_slice(&(rel as i32).to_le_bytes());
        }
        let entry = self.mcp;
        self.cur_gstub = usize::MAX;
        self.farr_cold()?;
        self.inline_stubs(ir, sn, env, stubs)?;
        self.start = self.mcp;
        self.entry_off = entry - self.start;
        Ok(self.end - self.start)
    }

    /// 141L (`budhoist`): an exit of the chunked loop body: `budget += cnt * n` (the chunk's iterations not run yet were charged), `cnt +=
    /// bias` (the true count); written in front of the exit's stub.
    fn bh_fixup(&mut self) {
        let Some((ra, n)) = self.bh else { return };
        // (MUTANT `v3_bh_fixup_bias_skip`: the exit does not add the bias to the count)
        if !crate::tr::mutants::active("v3_bh_fixup_bias_skip") {
            self.op_rm(0, true, &[0x03], ra, 15, self.abi.spill + 8 * BIAS_SLOT);
            // add ra, [bias]
        }
        self.op_rm(0, false, &[0x01], 0, 15, 0); // add dword [r15], eax
        self.put(&n.to_le_bytes());
        self.op_rr(0, true, &[0x69], 0, ra); // imul rax, ra, n
    }

    /// 141L (stage 3): the inline stubs (the old back end's `exit::inline_stub_ops` for a frameless snapshot), in front of the code: the
    /// exit counter (at `hot1` the exit diverts to the generic stub: the handler counts it and reports the hot exit), the slot stores (tag
    /// and payload from the register or spill slot of `Asm::loc`, constants as immediates), the budget refund, the jump through the exit's
    /// cell (the tier-1 landing, or the side trace attached there). A snapshot with an entry that has no location keeps the generic stub.
    /// The guards' jumps recorded during the pass are pointed at the stub.
    fn inline_stubs(
        &mut self,
        ir: &Ir,
        sn: &Snapper,
        env: TraceEnv,
        stubs: &[StubInfo],
    ) -> Result<(), AsmErr> {
        self.n_inline = 0;
        if self.gpatch.is_empty() {
            return Ok(());
        }
        let mut want = [false; super::snap::MAX_SNAPS as usize];
        for &(_, k) in &self.gpatch {
            want[k as usize] = true;
        }
        let mut at = [0u32; super::snap::MAX_SNAPS as usize];
        let rb = self.abi.base;
        for k in 0..sn.nsnap {
            if !want[k as usize] {
                continue;
            }
            if self.mcp < 4096 {
                return Err(AsmErr::Full);
            }
            if !ix!(self.istub, k)
                || sn.entries(k).iter().any(|&e| {
                    let r = snap_ref(e);
                    !is_k(r) && ir.at(r).t & T_MASK > T_TRUE && self.loc(r) == (RID_NONE, SPS_NONE)
                })
            {
                if k >= self.bh_k0 {
                    // (budhoist) a trampoline: the fix-up, then the generic stub
                    self.jmp(ix!(self.stub, k) as usize);
                    self.bh_fixup();
                    at[k as usize] = self.mcp as u32;
                }
                continue;
            }
            let refund = stubs.get(k as usize).map_or(0, |x| x.refund);
            // (backwards) the jump through the cell
            self.put(&[0xFF, 0xE0]); // jmp rax
            self.mov_rm(0, 0, 0); // mov rax, [rax]
            self.mov_ri(0, env.cells + 8 * u64::from(k));
            if refund != 0 {
                self.alu_mi_w(false, 0, 15, 0, refund); // add dword [r15], refund
            }
            for &e in sn.entries(k).iter().rev() {
                let r = snap_ref(e);
                let off = self.slot_off(snap_slot(e));
                let t = ir.at(r).t & T_MASK;
                if t > T_TRUE {
                    let po = off + lay::value::PAYLOAD as i32;
                    if is_k(r) {
                        let v = self.kbits(ir, r);
                        // (MUTANT `v3_istub_const_trunc`: a constant payload is stored as a sign-extended 32-bit immediate even when it does
                        // not fit)
                        if v as i64 == v as i64 as i32 as i64
                            || crate::tr::mutants::active("v3_istub_const_trunc")
                        {
                            self.mov_mi32(rb, po, v as i64 as i32);
                        } else {
                            self.mov_mr(rb, po, 0);
                            self.mov_ri(0, v);
                        }
                    } else {
                        let (g, sp) = self.loc(r);
                        if sp != SPS_NONE {
                            self.mov_mr(rb, po, 0);
                            self.mov_rm(0, self.abi.ea, self.abi.spill + 8 * (sp as i32 - 1));
                        } else {
                            self.mov_mr(rb, po, g);
                        }
                    }
                }
                // (MUTANT `v3_istub_pri_tag_skip`: the tag of a `nil` / `false` / `true` entry is not stored)
                if t > T_TRUE || !crate::tr::mutants::active("v3_istub_pri_tag_skip") {
                    self.mov_mi32(rb, off + lay::value::TAG as i32, i32::from(tag_of(t)));
                }
            }
            // the counter: `cmp [ctr], hot1; je generic; add [ctr], 1`
            self.alu_mi_w(false, 0, 0, 0, 1);
            self.jcc(CC_E, ix!(self.stub, k) as usize);
            self.alu_mi_w(false, 7, 0, 0, env.hot1);
            self.mov_ri(0, env.counters + 4 * u64::from(k));
            if k >= self.bh_k0 {
                self.bh_fixup();
            }
            at[k as usize] = self.mcp as u32;
            self.n_inline += 1;
        }
        for i in 0..self.gpatch.len() {
            let (pos, k) = self.gpatch[i];
            let t = at[k as usize] as i64;
            if t == 0 {
                continue;
            }
            // (`pos`: the rel32 field of the jump, the next instruction 4 bytes on)
            let pos = pos as usize;
            let rel = (t - (pos as i64 + 4)) as i32;
            self.buf[pos..pos + 4].copy_from_slice(&rel.to_le_bytes());
        }
        Ok(())
    }

    fn reset(&mut self, ir: &Ir) {
        self.mcp = BUF;
        self.end = BUF;
        self.err = None;
        self.free = self.abi.gmask | FPR_MASK;
        self.owner = [0; 32];
        self.nspill = 0;
        self.tmp = 0;
        self.nkp = 0;
        let n = (ir.nins - BIAS) as usize;
        self.reg[..n + 1].fill(RID_NONE);
        self.spill[..n + 1].fill(SPS_NONE);
        self.pinned = 0;
        self.pin_slot = [0; 32];
        self.nlivein = 0;
        self.cur = 0;
        self.gpatch.clear();
        self.fcold.clear();
        self.cur_gstub = usize::MAX;
        self.bh = None;
        self.bh_k0 = u32::MAX;
        self.bh_refill = 0;
        self.entry_off = 0;
        let lp = super::loop_::loop_ref(ir);
        self.loopsnap = 0;
        self.snap_pend = false;
        self.preg[..n + 1].fill(RID_NONE);
        if lp != 0 {
            self.plast[..n + 1].fill(0);
            self.hand[..n + 1].fill(0);
            self.lmark[..n + 1].fill(0);
        }
    }

    /// 141L: the snapshot in force at `LOOP` (the loop snapshot: the state at the head after an iteration).
    fn find_loopsnap(ir: &Ir, sn: &Snapper) -> u32 {
        let lp = super::loop_::loop_ref(ir);
        let mut k = sn.nsnap - 1;
        while k > 0 && ix!(sn.snaps, k).r as u32 > lp {
            k -= 1;
        }
        k
    }

    /// The loop (writeback of the last snapshot, the jump to the top) and the body, backwards.
    fn pass(&mut self, ir: &Ir, sn: &Snapper) -> Result<(), AsmErr> {
        if super::loop_::loop_ref(ir) != 0 {
            return self.pass_loop(ir, sn);
        }
        let wb = sn.nsnap - 1;
        if self.straight && self.link != 0 {
            // 141C: a side trace's link: the slots of the last snapshot stored, then `jmp [cell]`
            self.put(&[0xFF, 0xE0]); // jmp rax
            self.put(&[0x48, 0x8B, 0x00]); // mov rax, [rax]
            self.mov_ri(0, self.link);
            // 142C: the head the link continues at may run a lazy-aware trace (a recursive prototype): the running frame is the root of
            // the region it continues (no lazy frame below it: the frames of this trace are complete), as the old link's leave block sets
            // it; a stale `lazy_root` of an earlier region would be completed into frames of another function
            {
                use crate::tr::exit_area as xa;
                self.mov_mr(15, xa::FROM_R15 + xa::LAZY_ROOT as i32, 13);
            }
            // the poll before the link (the old side trace's `link_snap`): the stores are done, so the exit of the last snapshot
            // restores the same values again and lands at the head in tier 1
            if let Some(env) = self.abi.trace {
                self.jcc(CC_NE, ix!(self.stub, wb) as usize);
                match env.poll_disp {
                    Some(d) => self.cmp_mi8(15, d, 0),
                    None => {
                        self.cmp_mi8(0, 0, 0);
                        self.mov_ri(0, env.poll_addr);
                    }
                }
            }
            // (MUTANT `v3_link_no_writeback`: the link leaves the written slots in registers)
            if !crate::tr::mutants::active("v3_link_no_writeback") {
                self.writeback(ir, sn, wb);
            }
        } else if self.straight {
            // 141C: a straight trace ends with the exit of its last snapshot (always taken)
            self.jmp(ix!(self.stub, wb) as usize);
            // 143I: through the snapshot's inline stub (141L) when it has one: a straight trace left through the handler on every run
            if ix!(self.istub, wb) {
                self.gpatch.push((self.mcp as u32 + 1, wb as u16));
            }
            self.snap_alloc(ir, sn, wb);
        } else {
            self.put(&[0xE9, 0, 0, 0, 0]);
            self.loop_patch = self.mcp;
            self.writeback(ir, sn, wb);
        }
        let storm = self.abi.trace.is_some_and(|e| e.storm != 0);
        let mut cur = wb;
        let mut r = ir.nins - 1;
        while r >= REF_FIRST {
            if self.mcp < 4096 {
                return Err(AsmErr::Full);
            }
            while cur > 0 && r < ix!(sn.snaps, cur).r as u32 {
                cur -= 1;
                self.snap_alloc(ir, sn, cur);
            }
            let stub = ix!(self.stub, cur) as usize;
            self.cur = cur;
            self.cur_gstub = stub;
            *ixm!(self.guard_snap, Self::ri(r)) = cur as u16;
            self.tmp = 0;
            self.ins(ir, r, stub);
            self.flush_k();
            if let Some(e) = self.err {
                return Err(e);
            }
            if storm && t_isguard(ir.at(r).t) {
                // `if --ctr <= 0 { ctr = n; exit }` in front of the guard (memory and flags only)
                self.jcc(0xE, ix!(self.storm, cur) as usize);
                self.alu_mi(5, 15, self.abi.spill + 8 * STORM_SLOT, 1);
            }
            r -= 1;
        }
        if !self.straight {
            let top = self.mcp;
            let lp = self.loop_patch;
            let rel = top as i64 - lp as i64 - 5;
            self.buf[lp + 1..lp + 5].copy_from_slice(&(rel as i32).to_le_bytes());
        }
        Ok(())
    }

    /// One instruction of the backward walk with its snapshot bookkeeping (the range of snapshot `cur` entered going backward gets its
    /// entries allocated).
    #[inline(always)]
    fn walk1(&mut self, ir: &Ir, sn: &Snapper, r: u32, storm: bool) -> Result<(), AsmErr> {
        if self.mcp < 4096 {
            return Err(AsmErr::Full);
        }
        while self.cur > 0 && r < ix!(sn.snaps, self.cur).r as u32 {
            self.cur -= 1;
            self.snap_pend = true;
        }
        if self.snap_pend && t_isguard(ir.at(r).t) {
            self.snap_pend = false;
            self.snap_alloc(ir, sn, self.cur);
        }
        let stub = ix!(self.stub, self.cur) as usize;
        self.cur_gstub = stub;
        *ixm!(self.guard_snap, Self::ri(r)) = self.cur as u16;
        self.tmp = 0;
        self.ins(ir, r, stub);
        self.flush_k();
        if let Some(e) = self.err {
            return Err(e);
        }
        if storm && t_isguard(ir.at(r).t) {
            // `if --ctr <= 0 { ctr = n; exit }` in front of the guard (memory and flags only)
            self.jcc(0xE, ix!(self.storm, self.cur) as usize);
            self.alu_mi(5, 15, self.abi.spill + 8 * STORM_SLOT, 1);
        }
        Ok(())
    }

    /// 141L: a pre-roll value the loop body reads (an `AREF`, which is not materialised, stands for its operands).
    #[inline(always)]
    fn livein_add(&mut self, ir: &Ir, r: u32, lp: u32, by_ins: bool) {
        if r < REF_FIRST || r >= lp {
            return;
        }
        let i = ir.at(r);
        if i.o == AREF || i.o == ASREF || i.o == CARG {
            // (143I: a `CARG` is no value either: its leaves are what the call reads)
            self.livein_add(ir, i.op1 as u32, lp, by_ins);
            self.livein_add(ir, i.op2 as u32, lp, by_ins);
            return;
        }
        let m = ix!(self.lmark, Self::ri(r));
        let want = if by_ins { 2 } else { 1 };
        if m >= want {
            return;
        }
        if m == 0 {
            *ixm!(self.livein, self.nlivein) = r as u16;
            self.nlivein += 1;
        }
        *ixm!(self.lmark, Self::ri(r)) = want;
    }

    /// 141L: for every PHI's left value, the last ref of the loop body that reads it (an operand, through `reads`, or an entry of the snapshot of
    /// a guard: the range's last guard counts) into `plast` (one pass over the body and the snapshots), for the PHI register sharing rule; the
    /// right value itself reading the left value does not count (it reads it before it writes the register).
    fn phi_last_uses(&mut self, ir: &Ir, sn: &Snapper, lp: u32, first_phi: u32) {
        for p in first_phi..ir.nins {
            let i = ir.at(p);
            *ixm!(self.plast, Self::ri(i.op1 as u32)) = 1;
            *ixm!(self.pright, Self::ri(i.op1 as u32)) = u32::from(i.op2);
        }
        let mut lg = [0u16; super::snap::MAX_SNAPS as usize];
        let mut k = 0;
        let mut rd = [0u32; 4];
        for r in lp + 1..first_phi {
            while k + 1 < sn.nsnap && r >= ix!(sn.snaps, k + 1).r as u32 {
                k += 1;
            }
            if t_isguard(ir.at(r).t) {
                lg[k as usize] = r as u16;
            }
            let n = reads(ir, r, &mut rd);
            for &op in &rd[..n] {
                if op >= REF_FIRST
                    && op < lp
                    && ix!(self.plast, Self::ri(op)) != 0
                    && ix!(self.pright, Self::ri(op)) != r
                {
                    *ixm!(self.plast, Self::ri(op)) = r;
                }
            }
        }
        for k in 0..sn.nsnap {
            let g = u32::from(lg[k as usize]);
            if g == 0 {
                continue;
            }
            for &e in sn.entries(k) {
                let r = snap_ref(e);
                if r >= REF_FIRST && r < lp && ix!(self.plast, Self::ri(r)) != 0 {
                    let m = ixm!(self.plast, Self::ri(r));
                    *m = (*m).max(g);
                }
            }
        }
    }

    /// 141L: the loop (docs/JIT_TRACE.md 141L): `pre-roll; LOOP; body; PHIs`, assembled backwards as
    ///
    /// 1. the back edge: `jmp loop_top`, in front of it the PHI moves. Each PHI gets a reserved register `R` (`pinned`) for the whole loop:
    ///    its right value is computed into `R` directly when the left value is not read after it (*shared*: the left value takes `R` back
    ///    at the right's definition, going backward), else the left value holds `R` in the whole body and the back edge copies the right
    ///    value into it. A PHI's left value never gets a spill slot (its pre-roll spill would be stale in the body).
    /// 2. the live-ins (pre-roll values the body reads: operands, entries of the body's snapshots and of the loop snapshot) get a register
    ///    at the loop's end (operands, while one is free) or a spill slot: the register is the back edge's state.
    /// 3. the body, backwards (registers on demand as in the rolled pass).
    /// 4. at `LOOP`: a live-in that the body expects in another register than the back edge's is reloaded from its spill slot at the
    ///    loop's top (executed every iteration and on the entry from the pre-roll; a live-in that was evicted anywhere has a spill slot,
    ///    so its exits read the slot: one location per value for the exit descriptions); then the allocator takes the back edge's state.
    /// 5. the pre-roll, backwards, from that state.
    fn pass_loop(&mut self, ir: &Ir, sn: &Snapper) -> Result<(), AsmErr> {
        let lp = super::loop_::loop_ref(ir);
        let storm = self.abi.trace.is_some_and(|e| e.storm != 0);
        self.loopsnap = Self::find_loopsnap(ir, sn);
        // 1. the back edge and the PHIs
        self.put(&[0xE9, 0, 0, 0, 0]);
        self.loop_patch = self.mcp;
        let mut first_phi = ir.nins;
        while first_phi > lp + 1 && ir.at(first_phi - 1).o == PHI {
            first_phi -= 1;
        }
        self.phi_last_uses(ir, sn, lp, first_phi);
        let (mut ng, mut nf) = (0u32, 0u32);
        // 143I: a loop with calls (141C's helper calls: a call evicts every live register) keeps its PHIs out of the registers the call
        // sequence writes (the argument and result registers); a PHI register live across a call is saved and restored around it
        // (`ops::call`), and `rbp` is callee-saved
        let mut no_phi = 0;
        for r in lp + 1..first_phi {
            if let Some(cid) = Self::call_id(ir.at(r)) {
                no_phi |= Self::call_writes(cid);
            }
        }
        for p in (first_phi..ir.nins).rev() {
            let i = ir.at(p);
            let (a, b) = (i.op1 as u32, i.op2 as u32);
            let class = self.class_of(ir, a);
            let fpr = class == FPR_MASK;
            if (fpr && nf >= MAX_PHI_FPR) || (!fpr && ng >= MAX_PHI_GPR) {
                return Err(AsmErr::Full);
            }
            let f = self.free & class & !self.pinned & !no_phi;
            if f == 0 {
                return Err(AsmErr::Full);
            }
            let g = f.trailing_zeros() as Reg;
            if fpr {
                nf += 1;
            } else {
                ng += 1;
            }
            self.pinned |= 1 << g;
            *ixm!(self.preg, Self::ri(a)) = g;
            self.tmp = 0;
            // (MUTANT `v3_phi_share_always`: the right value takes the PHI register even when the left value is read after it)
            let shared = !is_k(b)
                && b > lp
                && ix!(self.reg, Self::ri(b)) == RID_NONE
                && (crate::tr::mutants::active("v3_phi_share_always")
                    || ix!(self.plast, Self::ri(a)) < b);
            if shared {
                // the right value is born in `R`; at its definition `R` passes to the left value
                *ixm!(self.reg, Self::ri(b)) = g;
                self.free &= !(1 << g);
                self.owner[g as usize] = b as u16;
                *ixm!(self.hand, Self::ri(b)) = a as u16;
            } else {
                *ixm!(self.reg, Self::ri(a)) = g;
                self.free &= !(1 << g);
                self.owner[g as usize] = a as u16;
                if is_k(b) {
                    let v = self.kbits(ir, b);
                    if fpr {
                        self.mov_rr(g, 0);
                        self.mov_ri(0, v);
                    } else {
                        self.mov_ri(g, v);
                    }
                } else {
                    let gb = self.opreg(ir, b, 0);
                    self.mov_rr(g, gb);
                }
            }
            if let Some(e) = self.err {
                return Err(e);
            }
        }
        // 2. the live-ins and their registers at the back edge
        let mut rd = [0u32; 4];
        for r in lp + 1..first_phi {
            if ir.at(r).o == NOP {
                continue;
            }
            let n = reads(ir, r, &mut rd);
            for &op in &rd[..n] {
                self.livein_add(ir, op, lp, true);
            }
        }
        for k in self.loopsnap..sn.nsnap {
            for &e in sn.entries(k) {
                self.livein_add(ir, snap_ref(e), lp, false);
            }
        }
        for j in 0..self.nlivein {
            let v = ix!(self.livein, j) as u32;
            let i = Self::ri(v);
            if ix!(self.preg, i) == RID_NONE && ix!(self.reg, i) == RID_NONE {
                let f = self.free & self.class_of(ir, v) & !self.pinned;
                if ix!(self.lmark, i) == 2 && f != 0 {
                    let g = f.trailing_zeros() as Reg;
                    *ixm!(self.reg, i) = g;
                    self.free &= !(1 << g);
                    self.owner[g as usize] = v as u16;
                } else {
                    self.spill_slot(v);
                }
            }
            *ixm!(self.endreg, j) = ix!(self.reg, i);
        }
        // 3. the body
        self.cur = sn.nsnap - 1;
        self.snap_pend = true;
        let mut r = first_phi - 1;
        self.tail_patch = 0;
        if !storm {
            if let Some(next) = self.loop_tail(ir, sn, lp, first_phi) {
                r = next;
            }
        }
        let body_end = if self.bh.is_some() { lp + 2 } else { lp };
        while r > body_end {
            self.walk1(ir, sn, r, storm)?;
            let a = ix!(self.hand, Self::ri(r)) as u32;
            if a != 0 {
                // a shared PHI's right value: going backward, its register passes to the left value
                let g = ix!(self.preg, Self::ri(a));
                let ga = ix!(self.reg, Self::ri(a));
                if ga != g {
                    if self.free & (1 << g) == 0 {
                        return Err(AsmErr::Full);
                    }
                    if ga != RID_NONE {
                        // (the right's instruction read the left value from another register: copied there in front of it)
                        self.mov_rr(ga, g);
                        self.free |= 1 << ga;
                        self.owner[ga as usize] = 0;
                    }
                    *ixm!(self.reg, Self::ri(a)) = g;
                    self.free &= !(1 << g);
                    self.owner[g as usize] = a as u16;
                }
            }
            r -= 1;
        }
        // 4. `LOOP`: the live-ins from the back edge's registers to the body's
        for j in 0..self.nlivein {
            let v = ix!(self.livein, j) as u32;
            let i = Self::ri(v);
            let top = ix!(self.reg, i);
            let end = ix!(self.endreg, j);
            if ix!(self.preg, i) != RID_NONE {
                continue;
            }
            // (MUTANT `v3_livein_reload_skip`: the reload at the loop's top is not written)
            if top != end && top != RID_NONE {
                let s = self.spill_slot(v);
                if !crate::tr::mutants::active("v3_livein_reload_skip") {
                    self.mov_rm(top, self.abi.ea, self.abi.spill + 8 * (s as i32 - 1));
                }
            }
        }
        // (only the live-ins and the PHIs' left values may hold a register at the top: anything else is a value the scans of step 2 missed)
        let mut m = !self.free & (self.abi.gmask | FPR_MASK);
        while m != 0 {
            let g = m.trailing_zeros();
            m &= m - 1;
            let o = self.owner[g as usize] as u32;
            if o >= REF_FIRST
                && o < lp
                && ix!(self.lmark, Self::ri(o)) == 0
                && ix!(self.preg, Self::ri(o)) == RID_NONE
            {
                return Err(AsmErr::Full);
            }
        }
        // (every PHI's left value is in its register at the top)
        for p in first_phi..ir.nins {
            let a = ir.at(p).op1 as u32;
            if ix!(self.reg, Self::ri(a)) != ix!(self.preg, Self::ri(a)) {
                return Err(AsmErr::Full);
            }
        }
        if let Some(e) = self.err {
            return Err(e);
        }
        let top = self.mcp;
        self.free = self.abi.gmask | FPR_MASK;
        self.owner = [0; 32];
        for j in 0..self.nlivein {
            let v = ix!(self.livein, j) as u32;
            if ix!(self.preg, Self::ri(v)) != RID_NONE {
                continue;
            }
            let g = ix!(self.endreg, j);
            *ixm!(self.reg, Self::ri(v)) = g;
            if g != RID_NONE {
                self.free &= !(1 << g);
                self.owner[g as usize] = v as u16;
            }
        }
        for p in first_phi..ir.nins {
            let a = ir.at(p).op1 as u32;
            let g = ix!(self.preg, Self::ri(a));
            self.free &= !(1 << g);
            self.owner[g as usize] = a as u16;
        }
        if let Some((ra, n)) = self.bh {
            self.bh_setup(ir, sn, lp, ra, n);
        }
        // 5. the pre-roll
        let mut r = lp - 1;
        while r >= REF_FIRST {
            self.walk1(ir, sn, r, storm)?;
            r -= 1;
        }
        if self.tail_patch != 0 {
            let tp = self.tail_patch;
            let rel = top as i64 - tp as i64 - 6;
            self.buf[tp + 2..tp + 6].copy_from_slice(&(rel as i32).to_le_bytes());
        } else {
            let lpp = self.loop_patch;
            let rel = top as i64 - lpp as i64 - 5;
            self.buf[lpp + 1..lpp + 5].copy_from_slice(&(rel as i32).to_le_bytes());
        }
        Ok(())
    }

    /// 141L: the fused loop tail (LuaJIT's inverted loop branch, `asm_loop_fixup`, with the count guard folded into the decrement). When the
    /// loop body ends with the `FORLOOP` pattern `NE cnt 0` (guard), `cnt' = ADD cnt -1`, `i' = ADD i k`, both PHIs shared and no other PHI
    /// move on the back edge, the tail is
    ///
    /// ```text
    /// add i, k; sub cnt, 1; jae top           (cnt was not 0: the next iteration)
    /// add cnt, 1; sub i, k; jmp exit           (cnt was 0: the guard's exit with the old values)
    /// ```
    ///
    /// instead of `cmp cnt, 0; je exit; add cnt, -1; add i, k; jmp top`. Returns the ref the body walk continues at (the guard's
    /// predecessor), `None` when the pattern does not apply (nothing emitted).
    fn loop_tail(&mut self, ir: &Ir, sn: &Snapper, lp: u32, first_phi: u32) -> Option<u32> {
        if first_phi < lp + 4 {
            return None;
        }
        let (g, c, iv) = (first_phi - 3, first_phi - 2, first_phi - 1);
        let (gi, ci, ii) = (ir.at(g), ir.at(c), ir.at(iv));
        let a = ci.op1 as u32;
        let b = ii.op1 as u32;
        let kint = |r: u32| is_k(r) && ir.at(r).o == KINT;
        if !(gi.o == NE
            && t_isguard(gi.t)
            && gi.op1 as u32 == a
            && kint(gi.op2 as u32)
            && ir.kint_val(gi.op2 as u32) == 0
            && ci.o == ADD
            && !t_isnum(ci.t)
            && kint(ci.op2 as u32)
            && ir.kint_val(ci.op2 as u32) == -1
            && ii.o == ADD
            && !t_isnum(ii.t)
            && kint(ii.op2 as u32)
            && a != b
            && ix!(self.hand, Self::ri(c)) as u32 == a
            && ix!(self.hand, Self::ri(iv)) as u32 == b)
        {
            return None;
        }
        // every PHI shared: the back edge is the bare `jmp` written in step 1 (dropped: the tail's `jae` is the back edge)
        for p in first_phi..ir.nins {
            let pi = ir.at(p);
            if is_k(pi.op2 as u32)
                || ix!(self.hand, Self::ri(pi.op2 as u32)) as u32 != pi.op1 as u32
            {
                return None;
            }
        }
        if self.loop_patch != self.mcp {
            return None;
        }
        let k = ir.kint_val(ii.op2 as u32);
        let (ra, rb) = (ix!(self.preg, Self::ri(a)), ix!(self.preg, Self::ri(b)));
        self.mcp += 5;
        // the snapshot of the guard
        for r in [iv, c, g] {
            while self.cur > 0 && r < ix!(sn.snaps, self.cur).r as u32 {
                self.cur -= 1;
                self.snap_pend = true;
            }
        }
        *ixm!(self.guard_snap, Self::ri(g)) = self.cur as u16;
        let stub = ix!(self.stub, self.cur) as usize;
        // (`budhoist`, section 61 of the old back end: the body starts with `POLL; BUDGET n`, the count register is read by the loop control only)
        let bh = bh_on() && ir.at(lp + 1).o == POLL && ir.at(lp + 2).o == BUDGET && {
            let mut rd = [0u32; 4];
            // (143I: and the body calls no helper: the chunked poll's latency argument is a call-free body's, section 61)
            (lp + 1..first_phi).all(|r| {
                r == g
                    || r == c
                    || Self::call_id(ir.at(r)).is_none() && {
                        let n = reads(ir, r, &mut rd);
                        !rd[..n].contains(&a)
                    }
            })
        };
        if bh {
            // (backwards) the chunk end: bias 0 is the loop's end (the guard's exit, exact: every chunk iteration ran and was charged),
            // else the true count of the next head is `cnt + bias` and the next chunk is set up
            self.put(&[0xE9, 0, 0, 0, 0]); // jmp setup (patched)
            self.bh_refill = self.mcp;
            self.op_rr(0, true, &[0x03], ra, 0); // add ra, rax
            self.bh = Some((ra, ir.at(lp + 2).op1 as i32));
            self.bh_k0 = self.loopsnap + 1;
        }
        let refill_at = self.mcp;
        self.jmp(stub);
        if ix!(self.istub, self.cur) || self.cur >= self.bh_k0 {
            self.gpatch.push((self.mcp as u32 + 1, self.cur as u16));
        }
        self.alu_ri(5, rb, k);
        // (MUTANT `v3_tail_undo_off`: the exit path restores the count one too high)
        self.alu_ri(
            0,
            ra,
            1 + i32::from(crate::tr::mutants::active("v3_tail_undo_off")),
        );
        if bh {
            self.jcc(CC_NE, refill_at);
            self.put(&[0x48, 0x85, 0xC0]); // test rax, rax
            self.mov_rm(0, 15, self.abi.spill + 8 * BIAS_SLOT);
        }
        self.put(&[0x0F, 0x83, 0, 0, 0, 0]); // jae top (patched)
        self.tail_patch = self.mcp;
        self.alu_ri(5, ra, 1);
        self.alu_ri(0, rb, k);
        // the right values are born in the PHI registers, which pass to the left values (as `walk1` + the hand-off would do)
        for (rv, lv, g) in [(iv, b, rb), (c, a, ra)] {
            let _ = rv;
            self.owner[g as usize] = lv as u16;
            *ixm!(self.reg, Self::ri(lv)) = g;
        }
        if self.snap_pend {
            self.snap_pend = false;
            self.snap_alloc(ir, sn, self.cur);
        }
        if let Some(e) = self.err {
            let _ = e;
            return None;
        }
        Some(g - 1)
    }

    /// 141L (`budhoist` + `pollk`, the old back end's section 61 / 63 for the v3 loop): the chunk setup in front of the loop's top (entered
    /// from the pre-roll and at every chunk end, with the count register `ra` holding the true `FORLOOP` count `c`): the poll (with the loop
    /// snapshot, before the charge as in the per-iteration order), then a chunk of `k = min(c + 1, 64)` iterations charged at once, the count
    /// register running `k - 1 .. 0` and the bias slot holding `c + 1 - k`; when the budget cannot pay the chunk, one iteration if it pays `n`,
    /// else the loop snapshot's exit with the budget uncharged (the per-iteration `BUDGET`'s exit). The body has no `POLL` / `BUDGET`; its exits
    /// pass the fix-up `budget += cnt * n; cnt += bias` (`inline_stubs`), so every exit sees the per-iteration form's budget and count.
    fn bh_setup(&mut self, ir: &Ir, sn: &Snapper, lp: u32, ra: Reg, n: i32) {
        let ls = self.loopsnap;
        self.cur_gstub = usize::MAX;
        *ixm!(self.guard_snap, Self::ri(lp + 1)) = ls as u16;
        *ixm!(self.guard_snap, Self::ri(lp + 2)) = ls as u16;
        self.snap_alloc(ir, sn, ls);
        let bias = self.abi.spill + 8 * BIAS_SLOT;
        let kn = (BH_K * i64::from(n)) as i32;
        let head = self.mcp;
        let exit_bud = ix!(self.stub, ls) as usize;
        // (backwards) slow: one iteration, or the loop snapshot's exit
        self.mov_ri(ra, 0);
        self.mov_mr(15, bias, ra);
        self.alu_mi_w(false, 5, 15, 0, n);
        self.jcc(CC_L, exit_bud);
        self.cmp_mi32(15, 0, n);
        let slow = self.mcp;
        // big: a chunk of 64, bias `c + 1 - 64`
        self.jmp(head);
        self.mov_ri(ra, (BH_K - 1) as u64);
        self.mov_mr(15, bias, 0);
        self.op_rm(0, true, &[0x8D], 0, ra, (1 - BH_K) as i32); // lea rax, [ra + 1 - K]
        self.alu_mi_w(false, 5, 15, 0, kn);
        self.jcc(CC_L, slow);
        self.cmp_mi32(15, 0, kn);
        let big = self.mcp;
        // small: one chunk for the c + 1 < 64 remaining iterations, bias 0
        self.jmp(head);
        self.mov_mi32(15, bias, 0);
        self.op_rm(0, false, &[0x29], 0, 15, 0); // sub dword [r15], eax
        self.jcc(CC_L, slow);
        self.op_rm(0, false, &[0x39], 0, 15, 0); // cmp dword [r15], eax
        self.put(&n.to_le_bytes());
        self.op_rr(0, true, &[0x69], 0, 0); // imul rax, rax, n
        self.op_rm(0, true, &[0x8D], 0, ra, 1); // lea rax, [ra + 1]
        self.jcc(0x3, big); // jae: c >= 63
        self.alu_ri(7, ra, (BH_K - 1) as i32);
        // the poll (the loop snapshot; the count and budget are the per-iteration form's here)
        let ps = self.poll_stub_loop;
        let env = self.abi.trace.expect("budhoist in the trace ABI");
        self.jcc(CC_NE, ps);
        match env.poll_disp {
            Some(d) => self.cmp_mi8(15, d, 0),
            None => {
                self.cmp_mi8(0, 0, 0);
                self.mov_ri(0, env.poll_addr);
            }
        }
        let setup = self.mcp;
        let rp = self.bh_refill;
        let rel = setup as i64 - rp as i64 - 5;
        self.buf[rp + 1..rp + 5].copy_from_slice(&(rel as i32).to_le_bytes());
    }

    /// Stores of snapshot `k`'s entries to their stack slots (the loop's writeback).
    fn writeback(&mut self, ir: &Ir, sn: &Snapper, k: u32) {
        // (MUTANT `v3_writeback_skip`: the first written slot is not stored at the loop's end)
        let skip = usize::from(crate::tr::mutants::active("v3_writeback_skip"));
        for &e in sn.entries(k).iter().skip(skip) {
            if e & SNAP_FRAME != 0 {
                continue;
            }
            let r = snap_ref(e);
            let t = ir.at(r).t;
            let off = self.slot_off(snap_slot(e));
            let rb = self.abi.base;
            self.tmp = 0;
            let tag = i32::from(tag_of(t));
            if t & T_MASK <= T_TRUE {
                // nil / false / true: the tag alone
                self.mov_mi32(rb, off + lay::value::TAG as i32, tag);
                continue;
            }
            let g = self.opreg(ir, r, 0);
            self.mov_mr(rb, off + lay::value::PAYLOAD as i32, g);
            self.mov_mi32(rb, off + lay::value::TAG as i32, tag);
            self.flush_k();
        }
    }

    /// One instruction (backward): register choices first, then the bytes from the last to the first.
    #[inline(always)]
    fn ins(&mut self, ir: &Ir, r: u32, stub: usize) {
        let i = ir.at(r);
        let guard = t_isguard(i.t);
        let (a, b) = (i.op1 as u32, i.op2 as u32);
        match i.o {
            SLOAD => {
                let off = self.slot_off(a);
                let rb = self.abi.base;
                let d = self.ra_dest(ir, r);
                if d != RID_NONE {
                    self.mov_rm(d, rb, off + lay::value::PAYLOAD as i32);
                }
                if guard && b & SL_TYPECHECK != 0 {
                    self.jcc(CC_NE, stub);
                    self.cmp_mi8(rb, off + lay::value::TAG as i32, tag_of(i.t));
                }
            }
            FLOAD => {
                let d = self.ra_dest(ir, r);
                if d == RID_NONE {
                    return;
                }
                let t = self.opreg(ir, a, 0);
                match b {
                    FL_TAB_LSIZENODE => self.movzx8_rm(d, t, lay::table::LSIZENODE as i32),
                    FL_TAB_NODE => self.mov_rm(d, t, lay::table::NODE as i32),
                    FL_TAB_META => self.mov_rm(d, t, lay::table::METATABLE as i32),
                    // (a 32-bit load zero-extends)
                    FL_TAB_ASIZE => self.op_rm(0, false, &[0x8B], d, t, lay::table::ASIZE as i32),
                    FL_TAB_ARRAY => self.mov_rm(d, t, lay::table::ARRAY as i32),
                    FL_STR_SHRLEN => self.movzx8_rm(d, t, lay::string::SHRLEN as i32),
                    FL_TAB_FLAGS => self.movzx8_rm(d, t, lay::table::FLAGS as i32),
                    _ => self.err = Some(AsmErr::Nyi(FLOAD)),
                }
            }
            EQ | NE | LT | GE | LE | GT | ULT | UGE => self.cmp(ir, i, stub),
            HREFK => {
                let k = ir.at(b);
                let off = (k.op2 as u32 & 0xFF) as i32 * lay::node::SIZE as i32;
                let d = self.ra_dest(ir, r);
                let node = self.opreg(ir, a, 0);
                // guard: the recorded node holds the key (its payload: an interned short string's address)
                if guard {
                    let t = self.pick(self.abi.gmask, 0);
                    let kp = self.kbits(ir, k.op1 as u32);
                    if d != RID_NONE {
                        self.op_rm(0, true, &[0x8D], d, node, off); // lea
                    }
                    self.jcc(CC_NE, stub);
                    self.op_rm(0, true, &[0x3B], t, node, off + lay::node::KEY as i32);
                    self.mov_ri(t, kp);
                } else if d != RID_NONE {
                    self.op_rm(0, true, &[0x8D], d, node, off);
                }
            }
            HMISS => {
                let k = ir.at(b);
                let ixn = k.op2 as u32 & 0xFF;
                let next = (k.op2 >> 8) as u8 as i8 as i32;
                let off = ixn as i32 * lay::node::SIZE as i32;
                let node = self.opreg(ir, a, 0);
                let t = self.pick(self.abi.gmask, 0);
                let kp = self.kbits(ir, k.op1 as u32);
                self.jcc(CC_NE, stub);
                self.cmp_mi32(node, off + lay::node::NEXT as i32, next);
                self.jcc(CC_E, stub);
                self.op_rm(0, true, &[0x3B], t, node, off + lay::node::KEY as i32);
                self.mov_ri(t, kp);
            }
            HLOAD => {
                let d = self.ra_dest(ir, r);
                let p = self.opreg(ir, a, 0);
                if d != RID_NONE {
                    self.mov_rm(d, p, lay::node::VAL as i32);
                }
                self.jcc(CC_NE, stub);
                self.cmp_mi8(p, lay::node::VAL_TT as i32, tag_of(i.t));
            }
            // the array reference is not materialised: the loads address the slot from its two operands
            AREF => {}
            ALOAD => {
                // the 5.5 array part: tag byte `k` at `array + 4 + k`, payload at `array - 8 * (k + 1)`
                let ar = ir.at(a);
                let (arr, idx) = (ar.op1 as u32, ar.op2 as u32);
                let d = self.ra_dest(ir, r);
                let rarr = self.opreg(ir, arr, 0);
                let tag = tag_of(i.t);
                let ttag = lay::table::ARRAY_TAG_BASE as i32;
                if is_k(idx) {
                    let k = ir.kint_val(idx);
                    if d != RID_NONE {
                        if d >= FPR {
                            self.op_rm(0xF2, false, &[0x0F, 0x10], d - FPR, rarr, -8 - 8 * k);
                        } else {
                            self.mov_rm(d, rarr, -8 - 8 * k);
                        }
                    }
                    self.jcc(CC_NE, stub);
                    self.cmp_mi8(rarr, ttag + k, tag);
                } else if b >= REF_FIRST {
                    // (141L) the negated index is an IR value (`fold::aload_nidx`); an index `x + kc` is addressed through `x` with `kc` in
                    // the displacements
                    let (x, kc) = aload_index(ir, idx, b);
                    let ridx = self.opreg(ir, x, 0);
                    if d != RID_NONE {
                        let rn = self.opreg(ir, b, 0);
                        if d >= FPR {
                            self.op_sib(
                                0xF2,
                                false,
                                &[0x0F, 0x10],
                                d - FPR,
                                rarr,
                                rn,
                                8,
                                -8 - 8 * kc,
                            );
                        } else {
                            self.op_sib(0, true, &[0x8B], d, rarr, rn, 8, -8 - 8 * kc);
                        }
                    }
                    self.jcc(CC_NE, stub);
                    self.put(&[tag]);
                    self.op_sib(0, false, &[0x80], 7, rarr, ridx, 1, ttag + kc);
                // cmp byte [arr + x + 4 + kc], tag
                } else {
                    let ridx = self.opreg(ir, idx, 0);
                    if d != RID_NONE {
                        let t = self.pick(self.abi.gmask, 0);
                        if d >= FPR {
                            self.op_sib(0xF2, false, &[0x0F, 0x10], d - FPR, rarr, t, 8, -8);
                        } else {
                            self.op_sib(0, true, &[0x8B], d, rarr, t, 8, -8);
                        }
                        self.op_rr(0, true, &[0xF7], 3, t); // neg t
                        self.mov_rr(t, ridx);
                    }
                    self.jcc(CC_NE, stub);
                    self.put(&[tag]);
                    self.op_sib(0, false, &[0x80], 7, rarr, ridx, 1, ttag); // cmp byte [arr + idx + 4], tag
                }
            }
            FARR => {
                // (143F) `test byte [t + flags], BITFARR; je exit`
                let t = self.opreg(ir, a, 0);
                // (MUTANT `v3_farr_guard_skip`: the float-array guard assembles to nothing)
                if crate::tr::mutants::active("v3_farr_guard_skip") {
                    return;
                }
                self.jcc(CC_E, stub);
                self.put(&[rn_core::table::BITFARR]);
                self.op_rm(0, false, &[0xF6], 0, t, lay::table::FLAGS as i32);
            }
            ALOADF => self.aloadf(ir, r, i, stub),
            // (143F) a store's address: not materialised (the store addresses the slot from its operands)
            ASREF => {}
            ASTORE => self.astore(ir, i),
            FCLR => {
                // (143F) `test byte [t + flags], BITFARR; je done; and byte [t + flags], !BITFARR`: no write when the bit is clear (the
                // common case of a table of integers)
                let t = self.opreg(ir, a, 0);
                let fl = lay::table::FLAGS as i32;
                let done = self.mcp;
                self.put(&[!rn_core::table::BITFARR]);
                self.op_rm(0, false, &[0x80], 4, t, fl);
                let n = (done - self.mcp) as u8;
                self.put(&[0x74, n]); // je done
                self.put(&[rn_core::table::BITFARR]);
                self.op_rm(0, false, &[0xF6], 0, t, fl);
            }
            UREF => {
                let d = self.ra_dest(ir, r);
                if d == RID_NONE {
                    return;
                }
                let c = self.opreg(ir, a, 0);
                self.mov_rm(d, c, (lay::lclosure::UPVALS + 8 * b as usize) as i32);
            }
            UVGE => {
                // the value pointer outside [base, base + 16 + lim): `(v - base) >=u lim + 16`
                let u = self.opreg(ir, a, 0);
                let t = self.pick(self.abi.gmask, 0);
                let lim = ir.kint_val(b);
                self.jcc(CC_B, stub);
                self.alu_ri(7, t, lim + lay::value::SIZE as i32);
                if self.abi.slot_bias != 0 {
                    // (trace ABI: the base register is slot 1; the range starts at slot 0)
                    self.alu_ri(0, t, -self.abi.slot_bias * lay::value::SIZE as i32);
                }
                self.op_rr(0, true, &[0x2B], t, self.abi.base); // sub t, base
                self.mov_rm(t, u, lay::upval::V as i32);
            }
            ULOAD => {
                let d = self.ra_dest(ir, r);
                let u = self.opreg(ir, a, 0);
                let t = self.pick(self.abi.gmask, 0);
                if d != RID_NONE {
                    self.mov_rm(d, t, lay::value::PAYLOAD as i32);
                }
                self.jcc(CC_NE, stub);
                self.cmp_mi8(t, lay::value::TAG as i32, tag_of(i.t));
                self.mov_rm(t, u, lay::upval::V as i32);
            }
            EQREF => {
                let c = self.opreg(ir, a, 0);
                let t = self.pick(self.abi.gmask, 0);
                let kp = self.kbits(ir, b);
                self.jcc(CC_NE, stub);
                self.op_rm(0, true, &[0x3B], t, c, lay::lclosure::PROTO as i32);
                self.mov_ri(t, kp);
            }
            ADD | SUB | MUL | DIV => self.arith(ir, r, i),
            NEG if !is_fpr_t(i.t) => {
                let d = self.ra_dest(ir, r);
                if d == RID_NONE {
                    return;
                }
                let s = if !is_k(a)
                    && ix!(self.reg, Self::ri(a)) == RID_NONE
                    && (self.pinned & (1 << d) == 0 || ix!(self.preg, Self::ri(a)) == d)
                {
                    self.take(a, d);
                    d
                } else {
                    self.opreg(ir, a, 0)
                };
                self.op_rr(0, true, &[0xF7], 3, d); // neg d
                self.mov_rr(d, s);
            }
            CONV => {
                let d = self.ra_dest(ir, r);
                if d == RID_NONE {
                    return;
                }
                let s = self.opreg(ir, a, 0);
                self.op_rr(0xF2, true, &[0x0F, 0x2A], d - FPR, s); // cvtsi2sd
                self.op_rr(0x66, false, &[0x0F, 0x57], d - FPR, d - FPR); // xorpd (breaks the dependency)
            }
            POLL => match self.abi.trace {
                None => {
                    let t = self.pick(self.abi.gmask, 0);
                    self.jcc(CC_NE, stub);
                    self.cmp_mi8(t, 0, 0);
                    self.mov_rm(t, 15, EA_POLL);
                }
                Some(env) => {
                    let ps = if self.cur != 0 && self.cur == self.loopsnap {
                        self.poll_stub_loop
                    } else {
                        self.poll_stub
                    };
                    self.jcc(CC_NE, ps);
                    match env.poll_disp {
                        Some(d) => self.cmp_mi8(15, d, 0),
                        None => {
                            self.cmp_mi8(0, 0, 0);
                            self.mov_ri(0, env.poll_addr);
                        }
                    }
                }
            },
            BUDGET => {
                let (ea, bo) = (self.abi.ea, self.abi.budget);
                if self.abi.trace.is_some() {
                    // (141L) `sub; jl`: an exhausted budget exits through the budget stub, which refunds the charge (the snapshot is
                    // the state at the head, uncharged)
                    let bs = self.bstub[usize::from(self.cur != 0 && self.cur == self.loopsnap)];
                    self.jcc(CC_L, bs);
                    self.alu_mi_w(false, 5, ea, bo, a as i32);
                } else {
                    // `budget < n`: exit before the charge
                    self.alu_mi_w(true, 5, ea, bo, a as i32);
                    self.jcc(CC_L, stub);
                    self.alu_mi_w(true, 7, ea, bo, a as i32);
                }
            }
            NOP | BASE | CARG => {}
            // 141C: the coverage ops (`asm_ops.rs`)
            CALLN => self.calln(ir, r, i, stub),
            TNEW => self.call(ir, r, super::call::CI_TNEW, &[a, b], Some(stub), true),
            NEWREF => self.call(ir, r, super::call::CI_NEWREF, &[a, b], Some(stub), true),
            FSTORE => self.call(ir, r, super::call::CI_SETMT, &[a, b], Some(stub), false),
            TBAR => self.barrier(ir, i, i.t & T_MASK == T_P64),
            HSTORE => self.hstore(ir, i),
            USTORE => self.ustore(ir, i),
            NEG | ABS | FSQRT | BNOT => self.unary(ir, r, i),
            MIN | MAX | BAND | BOR | BXOR | BSHL | BSHR => self.binary(ir, r, i),
            TOINT => self.toint(ir, r, i, stub),
            RETF => self.retf(ir, i, stub),
            TAILF => self.tailf(ir, i),
            o => self.err = Some(AsmErr::Nyi(o)),
        }
    }

    /// 143F: `ALOADF` (a float from a float array, its table's `FARR` guard precedes): `movsd d, [payload]; ucomisd d, d; jp cold` and
    /// nothing reads the tag byte unless the payload is a NaN. The cold block (trace ABI: in front of the code, [`Asm::farr_cold`])
    /// compares the tag: a float NaN goes back, a nil / empty slot (NaN payload by the invariant) exits. Test ABI: every NaN exits.
    fn aloadf(&mut self, ir: &Ir, r: u32, i: Ins, stub: usize) {
        let ar = ir.at(i.op1 as u32);
        let (arr, idx, b) = (ar.op1 as u32, ar.op2 as u32, i.op2 as u32);
        let mut d = self.ra_dest(ir, r);
        if d == RID_NONE {
            // (an unused element still has its type checked)
            d = self.pick(FPR_MASK, 0);
        }
        let rarr = self.opreg(ir, arr, 0);
        let ttag = lay::table::ARRAY_TAG_BASE as i32;
        // the payload's address (base, index, scale, displacement) and the tag's (base, index or none, displacement)
        let (pi, ps, pd, ti, td) = if is_k(idx) {
            let k = ir.kint_val(idx);
            (RID_NONE, 0, -8 - 8 * k, RID_NONE, ttag + k)
        } else if b >= REF_FIRST {
            let (x, kc) = aload_index(ir, idx, b);
            let ridx = self.opreg(ir, x, 0);
            let rn = self.opreg(ir, b, 0);
            (rn, 8, -8 - 8 * kc, ridx, ttag + kc)
        } else {
            let ridx = self.opreg(ir, idx, 0);
            let t = self.pick(self.abi.gmask, 0);
            (t, 8, -8, ridx, ttag)
        };
        if let Some(e) = self.err {
            let _ = e;
            return;
        }
        // (backwards) the NaN test, then the load
        // (MUTANT `v3_aloadf_nan_skip`: no NaN test: an empty slot reads as a float NaN)
        if !crate::tr::mutants::active("v3_aloadf_nan_skip") {
            if self.abi.trace.is_some() {
                let back = self.mcp as u32;
                self.put(&[0x0F, 0x8A, 0, 0, 0, 0]); // jp cold (patched)
                self.fcold.push(FCold {
                    jp: self.mcp as u32 + 2,
                    back,
                    base: rarr,
                    index: ti,
                    disp: td,
                    snap: self.cur as u16,
                    stub: stub as u32,
                });
            } else {
                self.jcc(0xA, stub); // jp exit
            }
            self.op_rr(0x66, false, &[0x0F, 0x2E], d - FPR, d - FPR); // ucomisd d, d
        }
        if pi == RID_NONE {
            self.op_rm(0xF2, false, &[0x0F, 0x10], d - FPR, rarr, pd);
        } else {
            self.op_sib(0xF2, false, &[0x0F, 0x10], d - FPR, rarr, pi, ps, pd);
            if b < REF_FIRST && !is_k(idx) {
                self.op_rr(0, true, &[0xF7], 3, pi); // neg t
                self.mov_rr(pi, ti);
            }
        }
    }

    /// 143F: `ASTORE (ASREF (AREF array idx) nidx) val`: the tag byte at `array + 4 + idx`, the payload at `array - 8 (idx + 1)` addressed
    /// through the negated index as `ALOAD` (an index `x + kc` through `x` with `kc` in the displacements). A nil stores a NaN payload while
    /// float arrays are on (the table may be one: the invariant holds for its nil slots), `false` / `true` the tag alone.
    fn astore(&mut self, ir: &Ir, i: Ins) {
        let sr = ir.at(i.op1 as u32);
        let ar = ir.at(sr.op1 as u32);
        let (arr, idx, b, v) = (ar.op1 as u32, ar.op2 as u32, sr.op2 as u32, i.op2 as u32);
        let t = ir.at(v).t & T_MASK;
        let rarr = self.opreg(ir, arr, 0);
        let ttag = lay::table::ARRAY_TAG_BASE as i32;
        let (pi, pd, ti, td) = if is_k(idx) {
            let k = ir.kint_val(idx);
            (RID_NONE, -8 - 8 * k, RID_NONE, ttag + k)
        } else if b >= REF_FIRST {
            let (x, kc) = aload_index(ir, idx, b);
            let ridx = self.opreg(ir, x, 0);
            let rn = self.opreg(ir, b, 0);
            (rn, -8 - 8 * kc, ridx, ttag + kc)
        } else {
            self.err = Some(AsmErr::Nyi(ASTORE));
            return;
        };
        // the payload: a register, an immediate, a 64-bit constant through a scratch register, nothing (`false` / `true`)
        let nil_nan = t == T_NIL && rn_core::table::BITFARR != 0 && rn_core::table::farr_on();
        let mut src = RID_NONE;
        let mut imm: Option<i32> = None;
        if t > T_TRUE {
            if is_k(v) {
                let kv = self.kbits(ir, v);
                if kv as i64 == kv as i64 as i32 as i64 {
                    imm = Some(kv as i64 as i32);
                } else {
                    src = self.pick(self.abi.gmask, 0);
                    self.kpend[self.nkp] = (src, RID_NONE, kv);
                    self.nkp += 1;
                }
            } else {
                src = self.opreg(ir, v, 0);
            }
        } else if nil_nan {
            imm = Some(-1);
        }
        if self.err.is_some() {
            return;
        }
        // (backwards) the payload store, then the tag store
        if src != RID_NONE || imm.is_some() {
            let (opc, pre, w, reg): (&[u8], u8, bool, Reg) = match (src, imm) {
                (s, None) if s >= FPR => (&[0x0F, 0x11], 0xF2, false, s - FPR),
                (s, None) => (&[0x89], 0, true, s),
                (_, Some(k)) => {
                    self.put(&k.to_le_bytes());
                    (&[0xC7], 0, true, 0)
                }
            };
            if pi == RID_NONE {
                self.op_rm(pre, w, opc, reg, rarr, pd);
            } else {
                self.op_sib(pre, w, opc, reg, rarr, pi, 8, pd);
            }
        }
        self.put(&[tag_of(t)]);
        if ti == RID_NONE {
            self.op_rm(0, false, &[0xC6], 0, rarr, td);
        } else {
            self.op_sib(0, false, &[0xC6], 0, rarr, ti, 1, td);
        }
    }

    /// 143F: the cold blocks of the `ALOADF`s whose payload was a NaN, in front of the code (after the pass, before the inline stubs, whose
    /// jumps they share through `gpatch`): `cmp byte [tag], LUA_VNUMFLT; jne exit; jmp back`.
    fn farr_cold(&mut self) -> Result<(), AsmErr> {
        for j in 0..self.fcold.len() {
            let c = self.fcold[j];
            if self.mcp < 4096 {
                return Err(AsmErr::Full);
            }
            self.jmp(c.back as usize);
            self.jmp_exit(CC_NE, c.stub as usize, u32::from(c.snap));
            self.put(&[rn_core::value::LUA_VNUMFLT]);
            if c.index == RID_NONE {
                self.op_rm(0, false, &[0x80], 7, c.base, c.disp);
            } else {
                self.op_sib(0, false, &[0x80], 7, c.base, c.index, 1, c.disp);
            }
            let at = self.mcp as i64;
            let pos = c.jp as usize;
            let rel = (at - (pos as i64 + 4)) as i32;
            self.buf[pos..pos + 4].copy_from_slice(&rel.to_le_bytes());
        }
        Ok(())
    }

    /// 143F: a conditional exit to snapshot `k`'s generic stub written outside the pass (pointed at the inline stub or the `budhoist`
    /// trampoline after the pass, as the pass's own guard jumps).
    fn jmp_exit(&mut self, cc: u8, stub: usize, k: u32) {
        let rel = stub as i64 - self.mcp as i64;
        let mut bb = [0x0F, 0x80 | cc, 0, 0, 0, 0];
        bb[2..6].copy_from_slice(&(rel as i32).to_le_bytes());
        self.put(&bb);
        if ix!(self.istub, k) || k >= self.bh_k0 {
            self.gpatch.push((self.mcp as u32 + 2, k as u16));
        }
    }

    fn cmp(&mut self, ir: &Ir, i: Ins, stub: usize) {
        let (a, b) = (i.op1 as u32, i.op2 as u32);
        // the guard exits when the asserted relation is false
        let cc_fail = match i.o {
            EQ => CC_NE,
            NE => CC_E,
            LT => 0xD,
            GE => 0xC,
            LE => 0xF,
            GT => 0xE,
            ULT => 0x3,
            _ => 0x2,
        };
        if is_fpr_t(i.t) {
            // `ucomisd`: an unordered result sets ZF, PF and CF; every guard below fails on it (the negated comparisons are the swapped
            // strict / non-strict ones: `NE` alone holds for a NaN, as in Lua)
            let ra = self.opreg(ir, a, 0);
            let rb = self.opreg(ir, b, 0);
            let (x, y, cc) = match i.o {
                LT => (rb, ra, 0x6), // b > a, else `jbe`
                LE => (rb, ra, 0x2), // b >= a, else `jb`
                GT => (ra, rb, 0x6),
                GE => (ra, rb, 0x2),
                EQ => (ra, rb, CC_NE),
                _ => (ra, rb, CC_E),
            };
            match i.o {
                EQ => {
                    self.jcc(CC_NE, stub);
                    self.jcc(0xA, stub); // jp
                }
                NE => {
                    self.jcc(CC_E, stub);
                    self.put(&[0x7A, 0x06]); // jp over the `je`
                }
                _ => self.jcc(cc, stub),
            }
            self.op_rr(0x66, false, &[0x0F, 0x2E], x - FPR, y - FPR); // ucomisd x, y
            return;
        }
        let ra = self.opreg(ir, a, 0);
        if is_k(b) {
            let kb = ir.at(b);
            if kb.o == KNULL {
                self.jcc(cc_fail, stub);
                self.op_rr(0, true, &[0x85], ra, ra); // test
                return;
            }
            let v = self.kbits(ir, b);
            if v as i64 as i32 as i64 as u64 == v {
                self.jcc(cc_fail, stub);
                self.alu_ri(7, ra, v as i64 as i32);
                return;
            }
        }
        let rb = self.opreg(ir, b, 0);
        self.jcc(cc_fail, stub);
        self.op_rr(0, true, &[0x3B], ra, rb);
    }

    fn arith(&mut self, ir: &Ir, r: u32, i: Ins) {
        let d = self.ra_dest(ir, r);
        if d == RID_NONE {
            return;
        }
        let (a, b) = (i.op1 as u32, i.op2 as u32);
        let int_kb = d < FPR && is_k(b) && (i.o == ADD || i.o == SUB);
        let fp_kb = d >= FPR && is_k(b) && ix!(self.kpos, BIAS - b) != 0;
        // b must not live in d (d is written with a first)
        let rb = if int_kb || fp_kb {
            RID_NONE
        } else {
            self.opreg(ir, b, 1 << d)
        };
        // the left operand takes the destination's register when it has none (LuaJIT `ra_left`), else it is moved there
        let ra = if a == b {
            rb
        } else if !is_k(a)
            && ix!(self.reg, Self::ri(a)) == RID_NONE
            && (self.pinned & (1 << d) == 0 || ix!(self.preg, Self::ri(a)) == d)
        {
            self.take(a, d);
            d
        } else if is_k(a) && (d < FPR || ix!(self.kpos, BIAS - a) != 0) {
            // (141L) a constant left operand is loaded into the destination itself (in front of the instruction)
            self.kpend[self.nkp] = if d >= FPR {
                (d, KPOOL, u64::from(ix!(self.kpos, BIAS - a)))
            } else {
                (d, RID_NONE, self.kbits(ir, a))
            };
            self.nkp += 1;
            d
        } else {
            self.opreg(ir, a, 1 << d)
        };
        if d >= FPR {
            let opc = match i.o {
                ADD => 0x58,
                SUB => 0x5C,
                MUL => 0x59,
                _ => 0x5E,
            };
            if fp_kb {
                let kp = ix!(self.kpos, BIAS - b) as usize;
                self.op_rip(0xF2, false, &[0x0F, opc], d - FPR, kp);
            } else {
                self.op_rr(0xF2, false, &[0x0F, opc], d - FPR, rb - FPR);
            }
        } else if i.o == ADD && !int_kb && ra != d && rb != d {
            // (141L) `lea d, [ra + rb]`
            self.op_sib(0, true, &[0x8D], d, ra, rb, 1, 0);
            return;
        } else if int_kb {
            let k = ir.kint_val(b);
            let k = if i.o == ADD { k } else { k.wrapping_neg() };
            if ra != d && k != i32::MIN {
                // (141L) `lea d, [ra + k]`: no copy first
                self.op_rm(0, true, &[0x8D], d, ra, k);
                return;
            }
            self.alu_ri(0, d, k);
        } else {
            match i.o {
                ADD => self.op_rr(0, true, &[0x03], d, rb),
                SUB => self.op_rr(0, true, &[0x2B], d, rb),
                _ => self.op_rr(0, true, &[0x0F, 0xAF], d, rb),
            }
        }
        self.mov_rr(d, ra);
    }

    /// 143F: the registers and spill slots (slot + 1, 0 none) of the first `n` instructions (`ref - BIAS`), kept by the exit descriptions.
    pub fn locs(&self, n: usize) -> (&[u8], &[u8]) {
        (&self.reg[..n], &self.spill[..n])
    }

    /// Where the exit finds the value of `r` (for the restore): a spill slot, a register, or nothing (a constant).
    pub fn loc(&self, r: u32) -> (Reg, u8) {
        if is_k(r) {
            return (RID_NONE, SPS_NONE);
        }
        (self.reg[Self::ri(r)], self.spill[Self::ri(r)])
    }
}

/// 141L: the index register operand of an `ALOAD` with the negated index `nidx` and the constant folded into the displacements: `(x, kc)`
/// with `idx = x + kc` when `nidx = NEG x` (`fold::aload_nidx`), else `(idx, 0)`.
#[inline(always)]
pub fn aload_index(ir: &Ir, idx: u32, nidx: u32) -> (u32, i32) {
    if nidx >= REF_FIRST && idx >= REF_FIRST {
        let n = ir.at(nidx);
        let x = n.op1 as u32;
        if n.o == NEG && x != idx {
            let ii = ir.at(idx);
            if ii.o == ADD && ii.op1 as u32 == x && is_k(ii.op2 as u32) {
                return (x, ir.kint_val(ii.op2 as u32));
            }
        }
    }
    (idx, 0)
}

/// 141L: the refs instruction `r` reads (its operands; an `ALOAD` reads its array reference's array, its index register and its negated
/// index, not the `AREF`). Up to 4, the count returned.
///
/// 143F: an `ALOADF` as an `ALOAD`; an `ASTORE` through its `ASREF` the same, and the value. 143I: a `CALLN` reads the leaves of its `CARG`
/// list (a `CARG` is no code: its operands are read by the call), its op2 is the call id. The other ops of 141C / 142C read their operands as
/// written (`TNEW` / `NEWREF` / `FSTORE` / `TBAR` / `HSTORE` / `USTORE` / `RETF` / `TAILF`, the bit and float ops, `TOINT`).
#[inline(always)]
pub fn reads(ir: &Ir, r: u32, out: &mut [u32; 4]) -> usize {
    let i = ir.at(r);
    match i.o {
        ALOAD | ALOADF => {
            let ar = ir.at(i.op1 as u32);
            if ar.o == AREF {
                let (x, _) = aload_index(ir, ar.op2 as u32, i.op2 as u32);
                *out = [ar.op1 as u32, x, i.op2 as u32, 0];
                return 3;
            }
        }
        ASTORE => {
            let sr = ir.at(i.op1 as u32);
            let ar = ir.at(sr.op1 as u32);
            if sr.o == ASREF && ar.o == AREF {
                let (x, _) = aload_index(ir, ar.op2 as u32, sr.op2 as u32);
                *out = [ar.op1 as u32, x, sr.op2 as u32, i.op2 as u32];
                return 4;
            }
        }
        CALLN => {
            let mut n = 0;
            carg_leaves(ir, i.op1 as u32, out, &mut n);
            return n.min(4);
        }
        // (no code: read through its call)
        CARG => return 0,
        _ => {}
    }
    out[0] = i.op1 as u32;
    out[1] = i.op2 as u32;
    2
}

/// 143I: the arguments of a `CALLN` (its `CARG` list flattened in order, at most 4 kept: a call with more is not assembled).
fn carg_leaves(ir: &Ir, a: u32, out: &mut [u32; 4], n: &mut usize) {
    if a == 0 {
        return;
    }
    if !is_k(a) && ir.at(a).o == CARG {
        let c = ir.at(a);
        carg_leaves(ir, c.op1 as u32, out, n);
        carg_leaves(ir, c.op2 as u32, out, n);
        return;
    }
    if *n < 4 {
        out[*n] = a;
    }
    *n += 1;
}

/// The value of snapshot entry ref `r` at an exit, read from the exit area (spill slot first, then the register).
pub fn exit_value(asm: &Asm, ir: &Ir, ea: &ExitArea, r: u32) -> u64 {
    if is_k(r) {
        return asm.kbits(ir, r);
    }
    let (g, s) = asm.loc(r);
    if s != SPS_NONE {
        ea.spill[s as usize - 1]
    } else if g >= FPR {
        ea.xmm[(g - FPR) as usize]
    } else if g != RID_NONE {
        ea.gpr[g as usize]
    } else {
        0
    }
}
