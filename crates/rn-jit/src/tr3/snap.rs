//! 138P: snapshots (LuaJIT `lj_snap.c`): a header per snapshot and packed `u32` entries in one map.
//!
//! Entry: `slot << 24 | flags | ref` (`SNAP_FRAME`: the slot holds a frame's function; `SNAP_NORESTORE`). After the slot
//! entries the map holds the snapshot's pc and, per inlined frame (innermost last), one frame word (see [`Snapper::add`]).
//!
//! Which slots get an entry: LuaJIT scans every slot of the frame and skips an unmodified slot (its ref is the `SLOAD` of
//! itself). v3 keeps the same rule but lets the recorder say which slots it wrote since the trace start: a bit set over the
//! slots ([`Written`]); the scan visits only the set bits. A slot written back with its own `SLOAD` is still skipped.
//!
//! Merge (LuaJIT `lj_snap_add`): when no instruction was emitted since the previous snapshot, or the recorder asks for a
//! merge and no guard was emitted since, the new snapshot replaces the previous one (snapshot 0 is never replaced: its pc is
//! the trace's start; a `NOP` separates them as in LuaJIT).

use super::ir::*;
use super::{ix, ixm};

pub type SnapEntry = u32;
pub const SNAP_FRAME: u32 = 0x0001_0000;
pub const SNAP_CONT: u32 = 0x0002_0000;
pub const SNAP_NORESTORE: u32 = 0x0004_0000;

#[inline(always)]
pub const fn snap_slot(e: SnapEntry) -> u32 {
    e >> 24
}
#[inline(always)]
pub const fn snap_ref(e: SnapEntry) -> u32 {
    e & 0xFFFF
}

/// Most slots a recording may address (four 64-bit words of [`Written`]).
pub const MAX_SLOTS: usize = 256;
pub const MAX_SNAPS: u32 = 512;
pub const MAX_SNAPMAP: u32 = 16384;

/// A snapshot header (LuaJIT `SnapShot`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Snap {
    /// Offset of the first entry in the map.
    pub mapofs: u32,
    /// First instruction ref covered by this snapshot.
    pub r: u16,
    /// Number of slot entries.
    pub nent: u16,
    /// Slots of the frame (exclusive top, relative to the trace's base).
    pub nslots: u16,
    /// Number of inlined frames (their words follow the pc word).
    pub nframes: u8,
    /// Times this exit was taken.
    pub count: u8,
}

/// The slots written since the start of the recording (one bit per slot relative to the trace's base).
#[derive(Clone, Copy, Default, Debug)]
pub struct Written(pub [u64; MAX_SLOTS / 64]);

impl Written {
    #[inline(always)]
    pub fn set(&mut self, s: u32) {
        *ixm!(self.0, s >> 6) |= 1u64 << (s & 63);
    }
    #[inline(always)]
    pub fn clear_all(&mut self) {
        self.0 = [0; MAX_SLOTS / 64];
    }
}

/// The snapshot arenas of one trace.
pub struct Snapper {
    pub snaps: Box<[Snap]>,
    pub map: Box<[SnapEntry]>,
    pub nsnap: u32,
    pub nmap: u32,
}

impl Default for Snapper {
    fn default() -> Self {
        Self::new()
    }
}

impl Snapper {
    pub fn new() -> Snapper {
        Snapper {
            snaps: vec![Snap::default(); MAX_SNAPS as usize].into_boxed_slice(),
            map: vec![0; MAX_SNAPMAP as usize].into_boxed_slice(),
            nsnap: 0,
            nmap: 0,
        }
    }

    #[inline(always)]
    pub fn reset(&mut self) {
        self.nsnap = 0;
        self.nmap = 0;
    }

    /// Room for one more snapshot of `nslots` slots and `nframes` frames (asked by the recorder once per bytecode).
    #[inline(always)]
    pub fn has_room(&self, nslots: u32, nframes: u32) -> bool {
        self.nsnap + 1 < MAX_SNAPS && self.nmap + nslots + nframes + 2 < MAX_SNAPMAP
    }

    /// Adds a snapshot of `slots[..nslots]` (TRefs; 0 = not loaded) at `pc` with the frame words `frames`.
    /// `mergesnap`: the recorder allows a merge when no guard was emitted since the previous snapshot.
    #[inline]
    pub fn add(
        &mut self,
        ir: &mut Ir,
        slots: &[TRef; MAX_SLOTS],
        written: &Written,
        nslots: u32,
        pc: u32,
        frames: &[u32],
        mergesnap: bool,
    ) {
        let mut nsnap = self.nsnap;
        let mut ofs = self.nmap;
        if nsnap > 0
            && (ix!(self.snaps, nsnap - 1).r as u32 == ir.nins
                || (mergesnap
                    && (!t_isguard(ir.guardemit)
                        || crate::tr::mutants::active("v3_snap_merge_guard_ignored"))))
        {
            if nsnap == 1 {
                ir.emit_nofold(NOP, T_NIL, 0, 0);
            } else {
                nsnap -= 1;
                ofs = ix!(self.snaps, nsnap).mapofs;
            }
        }
        ir.guardemit = 0;
        let start = ofs;
        let nw = (nslots as usize).div_ceil(64);
        for w in 0..nw {
            let mut bits = ix!(written.0, w);
            if w + 1 == nw && nslots & 63 != 0 {
                bits &= (1u64 << (nslots & 63)) - 1;
            }
            while bits != 0 {
                let s = (w as u32) << 6 | bits.trailing_zeros();
                bits &= bits - 1;
                let tr = ix!(slots, s);
                let r = tref_ref(tr);
                if r == 0 {
                    continue;
                }
                if tr & (TREF_FRAME | TREF_CONT) == 0 {
                    let ins = ir.at(r);
                    if ins.o == SLOAD && ins.op1 as u32 == s && ins.op2 as u32 & SL_INHERIT == 0 {
                        continue;
                    }
                }
                *ixm!(self.map, ofs) = s << 24 | (tr & (TREF_FRAME | TREF_CONT | TREF_REFMASK));
                ofs += 1;
            }
        }
        let nent = ofs - start;
        *ixm!(self.map, ofs) = pc;
        ofs += 1;
        for &f in frames {
            *ixm!(self.map, ofs) = f;
            ofs += 1;
        }
        *ixm!(self.snaps, nsnap) = Snap {
            mapofs: start,
            r: ir.nins as u16,
            nent: nent as u16,
            nslots: nslots as u16,
            nframes: frames.len() as u8,
            count: 0,
        };
        self.nsnap = nsnap + 1;
        self.nmap = ofs;
    }

    /// The slot entries of snapshot `i`.
    pub fn entries(&self, i: u32) -> &[SnapEntry] {
        let s = self.snaps[i as usize];
        &self.map[s.mapofs as usize..(s.mapofs + s.nent as u32) as usize]
    }
    /// The pc of snapshot `i`.
    pub fn pc(&self, i: u32) -> u32 {
        let s = self.snaps[i as usize];
        self.map[(s.mapofs + s.nent as u32) as usize]
    }
    /// The frame words of snapshot `i`.
    pub fn frames(&self, i: u32) -> &[u32] {
        let s = self.snaps[i as usize];
        let o = (s.mapofs + s.nent as u32 + 1) as usize;
        &self.map[o..o + s.nframes as usize]
    }
}
