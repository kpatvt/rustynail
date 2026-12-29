//! The [`Assembler`]: a safe x86-64 encoder writing into a `Vec<u8>`.

use super::regs::*;
use std::sync::atomic::{AtomicU32, Ordering};

/// A code position that can be referenced before it is bound (see [`Assembler::new_label`]).
///
/// A label remembers which assembler created it; using it with another assembler is reported as
/// [`AsmError::ForeignLabel`] by [`Assembler::finish`] (it never panics or indexes out of range).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Label {
    asm: u32,
    idx: u32,
}

impl Label {
    /// Section 112: the label number `idx` of the assembler `of` belongs to (see [`Assembler::label_at`]).
    pub fn renumber(of: Label, idx: u32) -> Label {
        Label { asm: of.asm, idx }
    }
}

static NEXT_ASM_ID: AtomicU32 = AtomicU32::new(1);

/// Errors reported by [`Assembler::finish`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AsmError {
    /// A label was referenced but never bound.
    UnboundLabel(Label),
    /// A label was bound more than once.
    LabelRebound(Label),
    /// A displacement does not fit in 32 bits.
    OutOfRange,
    /// A label created by a different [`Assembler`] was bound or referenced.
    ForeignLabel,
}

impl std::fmt::Display for AsmError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AsmError::UnboundLabel(l) => write!(f, "label {} referenced but never bound", l.idx),
            AsmError::LabelRebound(l) => write!(f, "label {} bound more than once", l.idx),
            AsmError::OutOfRange => write!(f, "branch displacement out of 32-bit range"),
            AsmError::ForeignLabel => write!(f, "label belongs to a different assembler"),
        }
    }
}

impl std::error::Error for AsmError {}

/// A memory operand `[base + index*scale + disp]`, or a RIP-relative label reference
/// `[rip + label + disp]`.
///
/// Every ModRM/SIB special case is handled by the encoder: `rsp`/`r12` bases get a SIB byte, `rbp`/`r13`
/// bases always get a displacement, and the shortest displacement size is chosen. `rsp` cannot be an index.
/// RIP-relative operands have no base or index (impossible to construct); their displacement is added to the
/// label's address (`rel32 = label + disp - end_of_instruction`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mem {
    base: Gpr,
    index: Option<(Gpr, u8)>,
    disp: i32,
    rip: Option<Label>,
}

impl Mem {
    /// `[base]`
    pub const fn base(base: Gpr) -> Mem {
        Mem {
            base,
            index: None,
            disp: 0,
            rip: None,
        }
    }

    /// `[base + disp]`
    pub const fn base_disp(base: Gpr, disp: i32) -> Mem {
        Mem {
            base,
            index: None,
            disp,
            rip: None,
        }
    }

    /// `[base + disp]` (alias of [`Mem::base_disp`]).
    pub const fn new(base: Gpr, disp: i32) -> Mem {
        Mem::base_disp(base, disp)
    }

    /// `[base + index*scale + disp]`. `scale` must be 1, 2, 4 or 8 and `index` must not be `rsp`
    /// (checked when the operand is encoded).
    pub const fn sib(base: Gpr, index: Gpr, scale: u8, disp: i32) -> Mem {
        Mem {
            base,
            index: Some((index, scale)),
            disp,
            rip: None,
        }
    }

    /// `[base + index*scale + disp]` (alias of [`Mem::sib`]).
    pub const fn indexed(base: Gpr, index: Gpr, scale: u8, disp: i32) -> Mem {
        Mem::sib(base, index, scale, disp)
    }

    /// `[rip + label]`: the 32-bit displacement is patched when the label is bound.
    pub const fn rip(label: Label) -> Mem {
        Mem::rip_disp(label, 0)
    }

    /// `[rip + label + disp]`: like [`Mem::rip`] with a constant added to the label's address.
    pub const fn rip_disp(label: Label, disp: i32) -> Mem {
        Mem {
            base: RAX,
            index: None,
            disp,
            rip: Some(label),
        }
    }

    /// The same operand with displacement `disp` (for RIP operands: the offset added to the label).
    pub const fn with_disp(self, disp: i32) -> Mem {
        Mem { disp, ..self }
    }

    /// Base register, `None` for RIP-relative operands.
    pub const fn base_reg(&self) -> Option<Gpr> {
        if self.rip.is_some() {
            None
        } else {
            Some(self.base)
        }
    }

    /// Index register and scale, if any (always `None` for RIP-relative operands).
    pub const fn index(&self) -> Option<(Gpr, u8)> {
        self.index
    }

    /// The displacement (for RIP operands: the constant added to the label's address).
    pub const fn disp(&self) -> i32 {
        self.disp
    }

    /// The label of a RIP-relative operand.
    pub const fn rip_label(&self) -> Option<Label> {
        self.rip
    }
}

#[derive(Clone, Copy)]
enum Rm {
    Reg(u8),
    Mem(Mem),
}

#[derive(Clone, Copy)]
struct Fixup {
    /// Offset of the 4-byte displacement field.
    pos: usize,
    label: Label,
    /// Bytes of the instruction that follow the displacement field (immediates).
    trail: usize,
    /// Constant added to the label's address.
    disp: i32,
    /// Section 132F: 1 = the field of a `jcc rel32` ([`Assembler::jcc_label`]), 2 = of a `jmp rel32` ([`Assembler::jmp_label`]), 0 = anything
    /// else; 3 / 4 = the same branches relaxed to `rel8` ([`Assembler::relax_branches`]: a one-byte field).
    kind: u8,
}

/// `target + disp - end` as a 32-bit displacement, or [`AsmError::OutOfRange`].
pub(super) fn rel32_value(target: usize, disp: i32, end: usize) -> Result<i32, AsmError> {
    let t = i64::try_from(target).map_err(|_| AsmError::OutOfRange)?;
    let e = i64::try_from(end).map_err(|_| AsmError::OutOfRange)?;
    let rel = t
        .checked_add(i64::from(disp))
        .and_then(|v| v.checked_sub(e))
        .ok_or(AsmError::OutOfRange)?;
    i32::try_from(rel).map_err(|_| AsmError::OutOfRange)
}

/// x86-64 instruction encoder with labels. Entirely safe code; the result is a plain `Vec<u8>`.
///
/// Conventions: methods taking a [`Size`] encode a 32- or 64-bit operation; `dst` comes first (Intel
/// order). Invalid operands (a bad scale, `rsp` as an index) panic: they are programming errors in the
/// code generator. Unbound, doubly bound and foreign labels are reported by [`Assembler::finish`].
pub struct Assembler {
    id: u32,
    buf: Vec<u8>,
    labels: Vec<Option<usize>>,
    fixups: Vec<Fixup>,
    error: Option<AsmError>,
    /// Section 132F: an alignment was emitted (offsets are not free to move: [`Assembler::relax_branches`] does nothing).
    aligned: bool,
    /// Section 132F: with [`Assembler::track_binds`], the labels in the order they were bound (increasing offsets: the relaxation remaps them
    /// in one merge).
    binds: Option<Vec<u32>>,
}

fn fits_i8(v: i32) -> bool {
    i8::try_from(v).is_ok()
}

impl Default for Assembler {
    fn default() -> Self {
        Self::new()
    }
}

impl Assembler {
    /// An empty assembler.
    pub fn new() -> Assembler {
        Assembler {
            id: NEXT_ASM_ID.fetch_add(1, Ordering::Relaxed),
            buf: Vec::new(),
            labels: Vec::new(),
            fixups: Vec::new(),
            error: None,
            aligned: false,
            binds: None,
        }
    }

    /// An empty assembler whose buffers hold `code` bytes and `labels` labels before they grow (section 49, `cspeed` lever `ENC`: the
    /// encoder of a whole program knows its size roughly; the code is the same as with [`Assembler::new`]).
    pub fn with_capacity(code: usize, labels: usize) -> Assembler {
        Assembler {
            id: NEXT_ASM_ID.fetch_add(1, Ordering::Relaxed),
            buf: Vec::with_capacity(code),
            labels: Vec::with_capacity(labels),
            fixups: Vec::with_capacity(labels + labels / 2),
            error: None,
            aligned: false,
            binds: None,
        }
    }

    /// Section 112 (`cspeed` lever `ENC2`): [`Assembler::with_capacity`] with `labels` labels created at once: label `k` of them is
    /// [`Assembler::label_at`]`(k)` (the encoder of a micro-op program names its labels by their program number).
    pub fn with_labels(code: usize, labels: usize) -> Assembler {
        Assembler {
            id: NEXT_ASM_ID.fetch_add(1, Ordering::Relaxed),
            buf: Vec::with_capacity(code),
            labels: vec![None; labels],
            fixups: Vec::with_capacity(labels + labels / 2),
            error: None,
            aligned: false,
            binds: None,
        }
    }

    /// Section 113D (`be2`): the references to labels emitted so far, in emission order (the labels by number: [`Assembler::label_at`]).
    pub fn fixup_count(&self) -> usize {
        self.fixups.len()
    }

    /// Section 113D (`be2`): a reference to `label` by the 32-bit field at `pos` of code already emitted (the field ends its instruction).
    pub fn fixup_plain(&mut self, pos: usize, label: Label) {
        self.fixups.push(Fixup {
            pos,
            label,
            trail: 0,
            disp: 0,
            kind: 0,
        });
    }

    /// Section 113D (`be2`): calls `f(position of the field, label number, plain)` for every reference to a label that is not this
    /// assembler's ([`Assembler::EXT`]); `plain`: the field ends its instruction and has no addend.
    pub fn ext_fixups(&self, mut f: impl FnMut(usize, u32, bool)) {
        for x in &self.fixups {
            if x.label.idx & Self::EXT != 0 {
                f(x.pos, x.label.idx & !Self::EXT, x.trail == 0 && x.disp == 0);
            }
        }
    }

    /// Section 113D (`be2`): empties the assembler (code, labels, references, error); its labels' numbers start again.
    pub fn reset(&mut self) {
        self.buf.clear();
        self.labels.clear();
        self.fixups.clear();
        self.error = None;
    }

    /// Section 113D (`be2`): the mark of a label number that is not this assembler's (a label of the program a blob is spliced into).
    pub const EXT: u32 = 1 << 31;

    /// Section 113D (`be2`): patches the references to this assembler's own labels (those without [`Assembler::EXT`]); an unbound one is
    /// reported by the assembler the code is spliced into (the field stays 0: a jump to the next instruction; the error is recorded here).
    pub fn resolve_own(&mut self) {
        for k in 0..self.fixups.len() {
            let f = self.fixups[k];
            if f.label.idx & Self::EXT != 0 {
                continue;
            }
            let Some(target) = self.labels.get(f.label.idx as usize).copied().flatten() else {
                self.error.get_or_insert(AsmError::UnboundLabel(f.label));
                continue;
            };
            match rel32_value(target, f.disp, f.pos + 4 + f.trail) {
                Ok(rel) => self.buf[f.pos..f.pos + 4].copy_from_slice(&rel.to_le_bytes()),
                Err(e) => {
                    self.error.get_or_insert(e);
                }
            }
        }
    }

    /// Section 113D (`be2`): an error recorded so far.
    pub fn error(&self) -> Option<AsmError> {
        self.error
    }

    /// Section 113D (`be2`): binds `l` to `off` (an offset of code already emitted: a label inside a spliced blob). Errors as [`Assembler::bind`].
    pub fn bind_at(&mut self, l: Label, off: usize) {
        let Some(slot) = (l.asm == self.id)
            .then(|| self.labels.get_mut(l.idx as usize))
            .flatten()
        else {
            self.error.get_or_insert(AsmError::ForeignLabel);
            return;
        };
        if slot.is_some() {
            self.error.get_or_insert(AsmError::LabelRebound(l));
        } else {
            *slot = Some(off);
            if let Some(b) = self.binds.as_mut() {
                b.push(l.idx);
            }
        }
    }

    /// Section 132F: records the order of the binds from here on (for [`Assembler::relax_branches`], which needs it).
    pub fn track_binds(&mut self, labels: usize) {
        self.binds = Some(Vec::with_capacity(labels));
    }

    /// Section 112: the label number `idx` of this assembler (one of [`Assembler::with_labels`]'s, or an earlier
    /// [`Assembler::new_label`]'s; a number that is neither is reported like a foreign label when it is bound or resolved).
    pub fn label_at(&self, idx: u32) -> Label {
        Label { asm: self.id, idx }
    }

    /// Section 112: [`Assembler::finish`] that also returns the offset of every label (`None`: never bound), in label order.
    #[allow(clippy::type_complexity)]
    pub fn finish_labels(mut self) -> Result<(Vec<u8>, Vec<Option<usize>>), AsmError> {
        let labels = std::mem::take(&mut self.labels);
        if let Some(e) = self.error {
            return Err(e);
        }
        for f in std::mem::take(&mut self.fixups) {
            if f.label.asm != self.id {
                return Err(AsmError::ForeignLabel);
            }
            let target = labels
                .get(f.label.idx as usize)
                .copied()
                .flatten()
                .ok_or(AsmError::UnboundLabel(f.label))?;
            if f.kind > 2 {
                // (section 132F: a relaxed branch: its one-byte field ends the instruction; MUTANT `relax_disp_from_start`: the displacement is
                // taken from the start of the instruction)
                let end = if crate::tr_mut_active("relax_disp_from_start") {
                    f.pos - 1
                } else {
                    f.pos + 1
                };
                let rel =
                    i8::try_from(target as i64 - end as i64).map_err(|_| AsmError::OutOfRange)?;
                self.buf[f.pos] = rel as u8;
                continue;
            }
            let end = f.pos + 4 + f.trail;
            let rel = rel32_value(target, f.disp, end)?;
            self.buf[f.pos..f.pos + 4].copy_from_slice(&rel.to_le_bytes());
        }
        Ok((self.buf, labels))
    }

    /// Current code offset (the offset of the next emitted byte).
    pub fn offset(&self) -> usize {
        self.buf.len()
    }

    /// The bytes emitted so far (label references are not patched until [`Assembler::finish`]).
    pub fn code(&self) -> &[u8] {
        &self.buf
    }

    /// Offset a label was bound to, if bound.
    pub fn label_offset(&self, l: Label) -> Option<usize> {
        if l.asm != self.id {
            return None;
        }
        self.labels.get(l.idx as usize).copied().flatten()
    }

    /// Creates a fresh unbound label.
    pub fn new_label(&mut self) -> Label {
        self.labels.push(None);
        Label {
            asm: self.id,
            idx: u32::try_from(self.labels.len() - 1).expect("too many labels"),
        }
    }

    /// Binds `l` to the current offset. Never panics: binding twice is reported by [`Assembler::finish`]
    /// as [`AsmError::LabelRebound`], binding a label of another assembler as [`AsmError::ForeignLabel`]
    /// (the first such error is the one `finish` returns).
    pub fn bind(&mut self, l: Label) {
        let off = self.buf.len();
        let Some(slot) = (l.asm == self.id)
            .then(|| self.labels.get_mut(l.idx as usize))
            .flatten()
        else {
            self.error.get_or_insert(AsmError::ForeignLabel);
            return;
        };
        if slot.is_some() {
            self.error.get_or_insert(AsmError::LabelRebound(l));
        } else {
            *slot = Some(off);
            if let Some(b) = self.binds.as_mut() {
                b.push(l.idx);
            }
        }
    }

    /// S1 (`lazystub`): the plain references so far (fields without a trailing immediate or a constant, e.g. `jmp` / `jcc rel32`) to the labels with
    /// `want[index]`: `(label index, offset of the displacement field, offset of the end of the instruction)`.
    pub fn label_refs(&self, want: &[bool]) -> Vec<(u32, usize, usize)> {
        self.fixups
            .iter()
            .filter(|f| {
                f.label.asm == self.id
                    && f.trail == 0
                    && f.disp == 0
                    && want.get(f.label.idx as usize).copied().unwrap_or(false)
            })
            .map(|f| (f.label.idx, f.pos, f.pos + 4))
            .collect()
    }

    /// Resolves every label reference and returns the machine code, or the first error.
    pub fn finish(mut self) -> Result<Vec<u8>, AsmError> {
        if let Some(e) = self.error {
            return Err(e);
        }
        for f in std::mem::take(&mut self.fixups) {
            if f.label.asm != self.id {
                return Err(AsmError::ForeignLabel);
            }
            let target = self
                .labels
                .get(f.label.idx as usize)
                .copied()
                .flatten()
                .ok_or(AsmError::UnboundLabel(f.label))?;
            if f.kind > 2 {
                // (section 132F: a relaxed branch: its one-byte field ends the instruction; MUTANT `relax_disp_from_start`: the displacement is
                // taken from the start of the instruction)
                let end = if crate::tr_mut_active("relax_disp_from_start") {
                    f.pos - 1
                } else {
                    f.pos + 1
                };
                let rel =
                    i8::try_from(target as i64 - end as i64).map_err(|_| AsmError::OutOfRange)?;
                self.buf[f.pos] = rel as u8;
                continue;
            }
            let end = f.pos + 4 + f.trail;
            let rel = rel32_value(target, f.disp, end)?;
            self.buf[f.pos..f.pos + 4].copy_from_slice(&rel.to_le_bytes());
        }
        Ok(self.buf)
    }

    // ---------------------------------------------------------------- raw emission

    fn b(&mut self, byte: u8) {
        self.buf.push(byte);
    }

    fn imm8(&mut self, v: i8) {
        self.buf.push(v as u8);
    }

    fn imm32(&mut self, v: i32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    /// Emits a label-relative 32-bit field (`trail` = instruction bytes following it).
    fn rel32(&mut self, label: Label, trail: usize, disp: i32) {
        if label.asm != self.id {
            self.error.get_or_insert(AsmError::ForeignLabel);
        }
        self.fixups.push(Fixup {
            pos: self.buf.len(),
            label,
            trail,
            disp,
            kind: 0,
        });
        self.buf.extend_from_slice(&[0; 4]);
    }

    /// Section 132F (`RUSTYNAIL_JIT_ENC` bit 1, tier 1): rewrites every `jcc rel32` / `jmp rel32` to a bound label of this assembler whose
    /// displacement fits a byte into its `rel8` form (2 bytes instead of 6 / 5) and moves the code behind it, the labels and the other fields.
    /// Sound in one pass: removing bytes never lengthens the distance between a branch and its target (no alignment padding can grow: an
    /// assembler that aligned or padded a region is left as it is, `aligned`). Returns the bytes saved. Call before [`Assembler::finish`] /
    /// [`Assembler::finish_labels`], with no reference handed out by offset ([`Assembler::label_refs`]).
    pub fn relax_branches(&mut self) -> usize {
        if self.error.is_some() || self.aligned || self.binds.is_none() {
            return 0;
        }
        let id = self.id;
        // the candidates: (index of the fixup, start of the instruction, its length)
        let mut cut: Vec<(usize, usize, usize)> = Vec::with_capacity(self.fixups.len() / 2);
        let lim: i64 = 127;
        let buf = &self.buf[..];
        for (i, f) in self.fixups.iter().enumerate() {
            if f.kind == 0 || f.kind > 2 || f.label.asm != id || f.trail != 0 || f.disp != 0 {
                continue;
            }
            let Some(Some(t)) = self.labels.get(f.label.idx as usize).copied() else {
                continue;
            };
            let d = t as i64 - (f.pos + 4) as i64;
            if d > lim || d < -128 {
                continue;
            }
            let (start, len) = if f.kind == 1 {
                (f.pos - 2, 6)
            } else {
                (f.pos - 1, 5)
            };
            let ok = if f.kind == 1 {
                buf[start] == 0x0F && buf[start + 1] & 0xF0 == 0x80
            } else {
                buf[start] == 0xE9
            };
            if ok {
                cut.push((i, start, len));
            }
        }
        if cut.is_empty() {
            return 0;
        }
        // old offset -> new offset: minus the bytes removed by the shortened instructions that end at or before it: `ends[k]` = (end of the
        // k-th shortened instruction, bytes removed up to it); the fields come in order (merged), the labels are looked up
        let ends: Vec<(usize, usize)> = {
            let mut acc = 0usize;
            cut.iter()
                .map(|&(_, st, len)| {
                    acc += len - 2;
                    (st + len, acc)
                })
                .collect()
        };
        let map = |old: usize| -> usize {
            let k = ends.partition_point(|&(e, _)| e <= old);
            if k == 0 {
                old
            } else {
                old - ends[k - 1].1
            }
        };
        let mut nb: Vec<u8> = Vec::with_capacity(self.buf.len());
        let mut from = 0usize;
        for &(_, st, len) in &cut {
            nb.extend_from_slice(&self.buf[from..st]);
            if len == 6 {
                nb.push(0x70 | (self.buf[st + 1] & 0x0F));
            } else {
                nb.push(0xEB);
            }
            nb.push(0);
            from = st + len;
        }
        nb.extend_from_slice(&self.buf[from..]);
        let saved = self.buf.len() - nb.len();
        self.buf = nb;
        // the labels in bind order (increasing offsets): merged with `ends`
        {
            let binds = self.binds.take().unwrap_or_default();
            let (mut k, mut last) = (0usize, 0usize);
            for &ix in &binds {
                if let Some(Some(off)) = self.labels.get_mut(ix as usize) {
                    if *off < last {
                        // (a label bound inside a spliced blob, behind the code: looked up)
                        *off = map(*off);
                        continue;
                    }
                    last = *off;
                    while k < ends.len() && ends[k].0 <= *off {
                        k += 1;
                    }
                    if k > 0 {
                        *off -= ends[k - 1].1;
                    }
                }
            }
        }
        let mut ci = 0usize;
        // (the merge cursor over `ends`; a field before the previous one is looked up)
        let (mut k, mut last) = (0usize, 0usize);
        for (i, f) in self.fixups.iter_mut().enumerate() {
            if ci < cut.len() && cut[ci].0 == i {
                // the one-byte field behind the short opcode: the bytes removed before this instruction
                let rem = if ci == 0 { 0 } else { ends[ci - 1].1 };
                f.pos = cut[ci].1 - rem + 1;
                f.kind += 2;
                ci += 1;
                continue;
            }
            if f.pos < last {
                f.pos = map(f.pos);
                continue;
            }
            last = f.pos;
            while k < ends.len() && ends[k].0 <= f.pos {
                k += 1;
            }
            if k > 0 {
                f.pos -= ends[k - 1].1;
            }
        }
        saved
    }

    /// Emits `[prefix] [REX] opcode... modrm [sib] [disp]` for `reg` (register number or `/digit`)
    /// and `rm`. `trail` is the number of immediate bytes the caller will append afterwards.
    #[allow(clippy::too_many_arguments)]
    #[inline(always)]
    fn rm_op(
        &mut self,
        prefix: Option<u8>,
        w: bool,
        opc: &[u8],
        reg: u8,
        rm: Rm,
        force_rex: bool,
        trail: usize,
    ) {
        if !matches!(rm, Rm::Mem(m) if m.rip.is_some()) {
            // (inlined into every emitter, so that the operand stays in registers; the bytes are written in place into 16 zeroed bytes at
            // the end, then the buffer is cut back to the instruction: no `memcpy` call of a variable length, no wide reload of bytes just
            // stored)
            let at = self.buf.len();
            self.buf.resize(at + 16, 0);
            let n = Self::rm_bytes(
                &mut self.buf[at..at + 16],
                prefix,
                w,
                opc,
                reg,
                rm,
                force_rex,
            );
            self.buf.truncate(at + n);
            return;
        }
        self.rm_op_plain(prefix, w, opc, reg, rm, force_rex, trail);
    }

    /// [`Assembler::rm_op`] for RIP-relative operands (section 137K: the path without the `ENC` lever was this one).
    #[allow(clippy::too_many_arguments)]
    #[inline(never)]
    fn rm_op_plain(
        &mut self,
        prefix: Option<u8>,
        w: bool,
        opc: &[u8],
        reg: u8,
        rm: Rm,
        force_rex: bool,
        trail: usize,
    ) {
        let (x, b) = match rm {
            Rm::Reg(n) => (0, n >> 3),
            Rm::Mem(m) if m.rip.is_some() => (0, 0),
            Rm::Mem(m) => (
                m.index.map_or(0, |(i, _)| i.index() >> 3),
                m.base.index() >> 3,
            ),
        };
        let rex = 0x40 | (u8::from(w) << 3) | ((reg >> 3) << 2) | (x << 1) | b;
        if let Some(p) = prefix {
            self.b(p);
        }
        if rex != 0x40 || force_rex {
            self.b(rex);
        }
        self.buf.extend_from_slice(opc);
        let reg3 = (reg & 7) << 3;
        match rm {
            Rm::Reg(n) => self.b(0xC0 | reg3 | (n & 7)),
            Rm::Mem(m) => self.modrm_mem(reg3, &m, trail),
        }
    }

    /// Section 49 (`cspeed` lever `ENC`): the bytes [`Assembler::rm_op`] appends, written into `t` (at least 16 bytes); returns their number. Not for a
    /// RIP-relative operand (it records a label fix-up: the plain path handles it). Same bytes, same panics.
    #[inline(always)]
    fn rm_bytes(
        t: &mut [u8],
        prefix: Option<u8>,
        w: bool,
        opc: &[u8],
        reg: u8,
        rm: Rm,
        force_rex: bool,
    ) -> usize {
        let mut n = 0usize;
        let (x, b) = match rm {
            Rm::Reg(r) => (0, r >> 3),
            Rm::Mem(m) => (
                m.index.map_or(0, |(i, _)| i.index() >> 3),
                m.base.index() >> 3,
            ),
        };
        let rex = 0x40 | (u8::from(w) << 3) | ((reg >> 3) << 2) | (x << 1) | b;
        if let Some(p) = prefix {
            t[n] = p;
            n += 1;
        }
        if rex != 0x40 || force_rex {
            t[n] = rex;
            n += 1;
        }
        for &o in opc {
            t[n] = o;
            n += 1;
        }
        let reg3 = (reg & 7) << 3;
        match rm {
            Rm::Reg(r) => {
                t[n] = 0xC0 | reg3 | (r & 7);
                n += 1;
            }
            Rm::Mem(m) => {
                let base3 = m.base.index() & 7;
                let (md, disp_len) = if m.disp == 0 && base3 != 5 {
                    (0u8, 0)
                } else if fits_i8(m.disp) {
                    (1, 1)
                } else {
                    (2, 4)
                };
                match m.index {
                    None if base3 != 4 => {
                        t[n] = (md << 6) | reg3 | base3;
                        n += 1;
                    }
                    _ => {
                        t[n] = (md << 6) | reg3 | 0b100;
                        n += 1;
                        let (ss, idx3) = match m.index {
                            None => (0, 4),
                            Some((i, scale)) => {
                                assert!(i != RSP, "rsp cannot be an index register");
                                let ss = match scale {
                                    1 => 0,
                                    2 => 1,
                                    4 => 2,
                                    8 => 3,
                                    _ => panic!("invalid scale {scale}"),
                                };
                                (ss, i.index() & 7)
                            }
                        };
                        t[n] = (ss << 6) | (idx3 << 3) | base3;
                        n += 1;
                    }
                }
                match disp_len {
                    1 => {
                        t[n] = m.disp as i8 as u8;
                        n += 1;
                    }
                    4 => {
                        t[n..n + 4].copy_from_slice(&m.disp.to_le_bytes());
                        n += 4;
                    }
                    _ => {}
                }
            }
        }
        n
    }

    fn modrm_mem(&mut self, reg3: u8, m: &Mem, trail: usize) {
        if let Some(label) = m.rip {
            self.b(reg3 | 0b101);
            self.rel32(label, trail, m.disp);
            return;
        }
        let base3 = m.base.index() & 7;
        let (md, disp_len) = if m.disp == 0 && base3 != 5 {
            (0u8, 0)
        } else if fits_i8(m.disp) {
            (1, 1)
        } else {
            (2, 4)
        };
        match m.index {
            None if base3 != 4 => self.b((md << 6) | reg3 | base3),
            _ => {
                self.b((md << 6) | reg3 | 0b100);
                let (ss, idx3) = match m.index {
                    None => (0, 4),
                    Some((i, scale)) => {
                        assert!(i != RSP, "rsp cannot be an index register");
                        let ss = match scale {
                            1 => 0,
                            2 => 1,
                            4 => 2,
                            8 => 3,
                            _ => panic!("invalid scale {scale}"),
                        };
                        (ss, i.index() & 7)
                    }
                };
                self.b((ss << 6) | (idx3 << 3) | base3);
            }
        }
        match disp_len {
            1 => self.imm8(m.disp as i8),
            4 => self.imm32(m.disp),
            _ => {}
        }
    }

    /// Integer `op r/m, reg`-style helper with no legacy prefix.
    #[inline(always)]
    fn int_op(&mut self, size: Size, opc: &[u8], reg: u8, rm: Rm, trail: usize) {
        self.rm_op(None, size == Size::S64, opc, reg, rm, false, trail);
    }

    /// Opcode with the register number added to the last opcode byte (`push`, `pop`, `mov r, imm`).
    fn opreg(&mut self, w: bool, opc: u8, r: Gpr) {
        let rex = 0x40 | (u8::from(w) << 3) | (r.index() >> 3);
        if rex != 0x40 {
            self.b(rex);
        }
        self.b(opc + (r.index() & 7));
    }

    // ---------------------------------------------------------------- misc

    /// Appends raw bytes (inline data such as constants or jump tables).
    pub fn emit_bytes(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// `int3`
    pub fn int3(&mut self) {
        self.b(0xCC);
    }

    /// `ret`
    pub fn ret(&mut self) {
        self.b(0xC3);
    }

    /// Pads with Intel's recommended multi-byte NOP sequences (at most 9 bytes each) until the offset is
    /// a multiple of `n` (a power of two). The absolute alignment holds only if the buffer is placed at
    /// an `n`-aligned address.
    pub fn align(&mut self, n: usize) {
        assert!(n.is_power_of_two(), "alignment must be a power of two");
        self.aligned = true;
        let pad = (n - (self.buf.len() & (n - 1))) & (n - 1);
        self.pad(pad);
    }

    /// [`Assembler::align`] to `n` followed by `extra` more bytes of padding, as ONE padding region that a short `jmp` skips when it holds more than one NOP
    /// (the region sits in the fall-through path of a trace entry: the head padding of a trace loop is executed once per entry otherwise, 11 % of the
    /// instructions of `programs/fib`). The bytes behind the `jmp` are never executed (NOPs, so the region disassembles cleanly).
    pub fn align_pad_skip(&mut self, n: usize, extra: usize) {
        assert!(n.is_power_of_two(), "alignment must be a power of two");
        self.aligned = true;
        let total = ((n - (self.buf.len() & (n - 1))) & (n - 1)) + extra;
        if total > 9 && total - 2 <= 127 {
            self.b(0xEB);
            self.b((total - 2) as u8);
            self.pad(total - 2);
        } else {
            self.pad(total);
        }
    }

    /// Section 107 (`headadapt`): [`Assembler::align_pad_skip`]'s region (the head padding of a trace loop: align to `n`, then `extra` more bytes) with a
    /// `jmp rel32` to `l` as its first five bytes and NOPs for the rest: the loop's selector, in the bytes that were padding (nothing moves). A region
    /// shorter than the `jmp` grows by `n` bytes (the head keeps its offset inside its line).
    pub fn align_pad_jmp(&mut self, n: usize, extra: usize, l: Label) {
        assert!(n.is_power_of_two(), "alignment must be a power of two");
        self.aligned = true;
        let mut total = ((n - (self.buf.len() & (n - 1))) & (n - 1)) + extra;
        if total < 5 {
            total += n;
        }
        self.jmp_label(l);
        self.pad(total - 5);
    }

    /// Emits exactly `pad` bytes of Intel's recommended multi-byte NOPs (at most 9 bytes each).
    pub fn pad(&mut self, mut pad: usize) {
        const NOPS: [&[u8]; 9] = [
            &[0x90],
            &[0x66, 0x90],
            &[0x0F, 0x1F, 0x00],
            &[0x0F, 0x1F, 0x40, 0x00],
            &[0x0F, 0x1F, 0x44, 0x00, 0x00],
            &[0x66, 0x0F, 0x1F, 0x44, 0x00, 0x00],
            &[0x0F, 0x1F, 0x80, 0x00, 0x00, 0x00, 0x00],
            &[0x0F, 0x1F, 0x84, 0x00, 0x00, 0x00, 0x00, 0x00],
            &[0x66, 0x0F, 0x1F, 0x84, 0x00, 0x00, 0x00, 0x00, 0x00],
        ];
        while pad > 0 {
            let k = pad.min(9);
            self.buf.extend_from_slice(NOPS[k - 1]);
            pad -= k;
        }
    }

    // ---------------------------------------------------------------- mov family

    /// `mov dst, src` (register to register).
    pub fn mov_rr(&mut self, size: Size, dst: Gpr, src: Gpr) {
        self.int_op(size, &[0x89], src.index(), Rm::Reg(dst.index()), 0);
    }

    /// Loads an immediate using the shortest encoding: `mov r32, imm32` (zero-extending) for
    /// `0..=u32::MAX`, `mov r/m64, imm32` (sign-extending) for negative `i32` values, else `movabs`.
    pub fn mov_ri(&mut self, dst: Gpr, imm: i64) {
        if let Ok(v) = u32::try_from(imm) {
            self.opreg(false, 0xB8, dst);
            self.buf.extend_from_slice(&v.to_le_bytes());
        } else if let Ok(v) = i32::try_from(imm) {
            self.int_op(Size::S64, &[0xC7], 0, Rm::Reg(dst.index()), 4);
            self.imm32(v);
        } else {
            self.opreg(true, 0xB8, dst);
            self.buf.extend_from_slice(&imm.to_le_bytes());
        }
    }

    /// `movabs dst, imm64`: always the 10-byte form (`REX.W B8+r imm64`), e.g. to load an absolute address.
    /// x86-64 has no absolute memory operand without a register: load the address with this (or
    /// [`Assembler::mov_ri`]) and use `[reg]`.
    pub fn mov_ri64(&mut self, dst: Gpr, imm: u64) {
        self.opreg(true, 0xB8, dst);
        self.buf.extend_from_slice(&imm.to_le_bytes());
    }

    /// `mov dst, [m]`
    pub fn mov_rm(&mut self, size: Size, dst: Gpr, m: Mem) {
        self.int_op(size, &[0x8B], dst.index(), Rm::Mem(m), 0);
    }

    /// `mov [m], src`
    pub fn mov_mr(&mut self, size: Size, m: Mem, src: Gpr) {
        self.int_op(size, &[0x89], src.index(), Rm::Mem(m), 0);
    }

    /// `mov qword/dword [m], imm32` (the 64-bit form sign-extends the immediate).
    pub fn mov_mi(&mut self, size: Size, m: Mem, imm: i32) {
        self.int_op(size, &[0xC7], 0, Rm::Mem(m), 4);
        self.imm32(imm);
    }

    /// `mov byte [m], imm8`
    pub fn mov_m8_i(&mut self, m: Mem, imm: i8) {
        self.int_op(Size::S32, &[0xC6], 0, Rm::Mem(m), 1);
        self.imm8(imm);
    }

    /// `mov byte [m], src8` (`spl`/`bpl`/`sil`/`dil` get the REX prefix they need).
    pub fn mov_m8_r(&mut self, m: Mem, src: Gpr) {
        let force = (4..8).contains(&src.index());
        self.rm_op(None, false, &[0x88], src.index(), Rm::Mem(m), force, 0);
    }

    /// `movzx dst32, byte [m]`
    pub fn movzx_rm8(&mut self, dst: Gpr, m: Mem) {
        self.int_op(Size::S32, &[0x0F, 0xB6], dst.index(), Rm::Mem(m), 0);
    }

    /// `movsxd dst64, dword [m]` (`48/4C 63 /r`).
    pub fn movsxd_rm32(&mut self, dst: Gpr, m: Mem) {
        self.int_op(Size::S64, &[0x63], dst.index(), Rm::Mem(m), 0);
    }

    /// `movzx dst32, src8`
    pub fn movzx_rr8(&mut self, dst: Gpr, src: Gpr) {
        let force = (4..8).contains(&src.index());
        self.rm_op(
            None,
            false,
            &[0x0F, 0xB6],
            dst.index(),
            Rm::Reg(src.index()),
            force,
            0,
        );
    }

    /// `lea dst, [m]`
    pub fn lea(&mut self, size: Size, dst: Gpr, m: Mem) {
        self.int_op(size, &[0x8D], dst.index(), Rm::Mem(m), 0);
    }

    // ---------------------------------------------------------------- ALU

    /// `op dst, src` for `add/or/adc/sbb/and/sub/xor/cmp`.
    pub fn alu_rr(&mut self, op: Alu, size: Size, dst: Gpr, src: Gpr) {
        self.int_op(
            size,
            &[((op as u8) << 3) | 1],
            src.index(),
            Rm::Reg(dst.index()),
            0,
        );
    }

    /// `op dst, imm` (`imm8` form when the value fits, else `imm32`).
    pub fn alu_ri(&mut self, op: Alu, size: Size, dst: Gpr, imm: i32) {
        self.alu_imm(op, size, Rm::Reg(dst.index()), imm);
    }

    /// `op dst, [m]`
    pub fn alu_rm(&mut self, op: Alu, size: Size, dst: Gpr, m: Mem) {
        self.int_op(size, &[((op as u8) << 3) | 3], dst.index(), Rm::Mem(m), 0);
    }

    /// `op [m], src`
    pub fn alu_mr(&mut self, op: Alu, size: Size, m: Mem, src: Gpr) {
        self.int_op(size, &[((op as u8) << 3) | 1], src.index(), Rm::Mem(m), 0);
    }

    /// `op qword/dword [m], imm`
    pub fn alu_mi(&mut self, op: Alu, size: Size, m: Mem, imm: i32) {
        self.alu_imm(op, size, Rm::Mem(m), imm);
    }

    fn alu_imm(&mut self, op: Alu, size: Size, rm: Rm, imm: i32) {
        if fits_i8(imm) {
            self.int_op(size, &[0x83], op as u8, rm, 1);
            self.imm8(imm as i8);
        } else {
            self.int_op(size, &[0x81], op as u8, rm, 4);
            self.imm32(imm);
        }
    }

    /// `test a, b` (also covers `test r, [m]`, which is the same operation: use [`Assembler::test_mr`]).
    pub fn test_rr(&mut self, size: Size, a: Gpr, b: Gpr) {
        self.int_op(size, &[0x85], b.index(), Rm::Reg(a.index()), 0);
    }

    /// `test r, imm32`
    pub fn test_ri(&mut self, size: Size, r: Gpr, imm: i32) {
        self.int_op(size, &[0xF7], 0, Rm::Reg(r.index()), 4);
        self.imm32(imm);
    }

    /// `test [m], r` (equivalently `test r, [m]`).
    pub fn test_mr(&mut self, size: Size, m: Mem, r: Gpr) {
        self.int_op(size, &[0x85], r.index(), Rm::Mem(m), 0);
    }

    /// `test qword/dword [m], imm32`
    pub fn test_mi(&mut self, size: Size, m: Mem, imm: i32) {
        self.int_op(size, &[0xF7], 0, Rm::Mem(m), 4);
        self.imm32(imm);
    }

    /// `cmp byte [m], imm8` (`80 /7 ib`; the immediate is compared as an unsigned byte pattern).
    pub fn cmp_m8_i(&mut self, m: Mem, imm: u8) {
        self.int_op(Size::S32, &[0x80], Alu::Cmp as u8, Rm::Mem(m), 1);
        self.b(imm);
    }

    /// `cmp word [m], imm16` (`66 81 /7 iw`).
    pub fn cmp_m16_i(&mut self, m: Mem, imm: u16) {
        self.rm_op(
            Some(0x66),
            false,
            &[0x81],
            Alu::Cmp as u8,
            Rm::Mem(m),
            false,
            2,
        );
        self.b(imm as u8);
        self.b((imm >> 8) as u8);
    }

    /// `test byte [m], imm8` (`F6 /0 ib`).
    pub fn test_m8_i(&mut self, m: Mem, imm: u8) {
        self.int_op(Size::S32, &[0xF6], 0, Rm::Mem(m), 1);
        self.b(imm);
    }

    /// `imul dst, src`
    pub fn imul_rr(&mut self, size: Size, dst: Gpr, src: Gpr) {
        self.int_op(size, &[0x0F, 0xAF], dst.index(), Rm::Reg(src.index()), 0);
    }

    /// `imul dst, [m]`
    pub fn imul_rm(&mut self, size: Size, dst: Gpr, m: Mem) {
        self.int_op(size, &[0x0F, 0xAF], dst.index(), Rm::Mem(m), 0);
    }

    /// `imul dst, src, imm` (`imm8` form when the value fits).
    pub fn imul_rri(&mut self, size: Size, dst: Gpr, src: Gpr, imm: i32) {
        if fits_i8(imm) {
            self.int_op(size, &[0x6B], dst.index(), Rm::Reg(src.index()), 1);
            self.imm8(imm as i8);
        } else {
            self.int_op(size, &[0x69], dst.index(), Rm::Reg(src.index()), 4);
            self.imm32(imm);
        }
    }

    /// `neg r`
    pub fn neg(&mut self, size: Size, r: Gpr) {
        self.int_op(size, &[0xF7], 3, Rm::Reg(r.index()), 0);
    }

    /// `not r`
    pub fn not(&mut self, size: Size, r: Gpr) {
        self.int_op(size, &[0xF7], 2, Rm::Reg(r.index()), 0);
    }

    /// `inc r`
    pub fn inc(&mut self, size: Size, r: Gpr) {
        self.int_op(size, &[0xFF], 0, Rm::Reg(r.index()), 0);
    }

    /// `dec r`
    pub fn dec(&mut self, size: Size, r: Gpr) {
        self.int_op(size, &[0xFF], 1, Rm::Reg(r.index()), 0);
    }

    /// `shl/shr/sar r, imm8`
    pub fn shift_ri(&mut self, op: Shift, size: Size, r: Gpr, imm: u8) {
        self.int_op(size, &[0xC1], op as u8, Rm::Reg(r.index()), 1);
        self.b(imm);
    }

    /// `shl/shr/sar r, cl`
    pub fn shift_cl(&mut self, op: Shift, size: Size, r: Gpr) {
        self.int_op(size, &[0xD3], op as u8, Rm::Reg(r.index()), 0);
    }

    /// Section 120D (S4): BMI2 `shlx` (`pp` 0x66) / `shrx` (0xF2) / `sarx` (0xF3) `dst, src, cnt` (64-bit, VEX.LZ.0F38.W1 F7 /r: the
    /// count in `VEX.vvvv`, any register). Requires BMI2: the caller must runtime-detect it.
    pub fn shiftx_rrr(&mut self, pp: u8, dst: Gpr, src: Gpr, cnt: Gpr) {
        let (d, s, c) = (dst.index(), src.index(), cnt.index());
        let ppb = match pp {
            0x66 => 1,
            0xF3 => 2,
            0xF2 => 3,
            _ => panic!("shiftx prefix"),
        };
        self.b(0xC4);
        // R X B (inverted), map 0F38
        self.b((u8::from(d < 8) << 7) | (1 << 6) | (u8::from(s < 8) << 5) | 0b00010);
        // W = 1, vvvv = !cnt, L = 0, pp
        self.b(0x80 | ((!c & 0xF) << 3) | ppb);
        self.b(0xF7);
        self.b(0xC0 | ((d & 7) << 3) | (s & 7));
    }

    /// `cqo` (sign-extend `rax` into `rdx:rax`).
    pub fn cqo(&mut self) {
        self.b(0x48);
        self.b(0x99);
    }

    /// `cdq` (sign-extend `eax` into `edx:eax`).
    pub fn cdq(&mut self) {
        self.b(0x99);
    }

    /// `idiv r` (signed divide of `rdx:rax` / `edx:eax`).
    pub fn idiv(&mut self, size: Size, r: Gpr) {
        self.int_op(size, &[0xF7], 7, Rm::Reg(r.index()), 0);
    }

    /// `mul r` (unsigned multiply `rdx:rax = rax * r`).
    pub fn mul1(&mut self, size: Size, r: Gpr) {
        self.int_op(size, &[0xF7], 4, Rm::Reg(r.index()), 0);
    }

    /// `div r` (unsigned divide of `rdx:rax` / `edx:eax`).
    pub fn div(&mut self, size: Size, r: Gpr) {
        self.int_op(size, &[0xF7], 6, Rm::Reg(r.index()), 0);
    }

    /// `bt r, bit_reg`
    pub fn bt_rr(&mut self, size: Size, r: Gpr, bit: Gpr) {
        self.int_op(size, &[0x0F, 0xA3], bit.index(), Rm::Reg(r.index()), 0);
    }

    /// `bt r, imm8`
    pub fn bt_ri(&mut self, size: Size, r: Gpr, imm: u8) {
        self.int_op(size, &[0x0F, 0xBA], 4, Rm::Reg(r.index()), 1);
        self.b(imm);
    }

    /// `setcc dst8` (`spl`/`bpl`/`sil`/`dil` get the REX prefix they need).
    pub fn setcc(&mut self, cc: Cond, dst: Gpr) {
        let force = (4..8).contains(&dst.index());
        self.rm_op(
            None,
            false,
            &[0x0F, 0x90 | cc as u8],
            0,
            Rm::Reg(dst.index()),
            force,
            0,
        );
    }

    /// `cmovcc dst, src`
    pub fn cmovcc(&mut self, cc: Cond, size: Size, dst: Gpr, src: Gpr) {
        self.int_op(
            size,
            &[0x0F, 0x40 | cc as u8],
            dst.index(),
            Rm::Reg(src.index()),
            0,
        );
    }

    // ---------------------------------------------------------------- stack and control flow

    /// `push r64`
    pub fn push(&mut self, r: Gpr) {
        self.opreg(false, 0x50, r);
    }

    /// `pop r64`
    pub fn pop(&mut self, r: Gpr) {
        self.opreg(false, 0x58, r);
    }

    /// `call r64`
    pub fn call_r(&mut self, r: Gpr) {
        self.int_op(Size::S32, &[0xFF], 2, Rm::Reg(r.index()), 0);
    }

    /// `call qword [m]`
    pub fn call_m(&mut self, m: Mem) {
        self.int_op(Size::S32, &[0xFF], 2, Rm::Mem(m), 0);
    }

    /// `call rel32` to a label.
    pub fn call_label(&mut self, l: Label) {
        self.b(0xE8);
        self.rel32(l, 0, 0);
    }

    /// Calls an absolute address: `movabs r11, addr; call r11` (13 bytes, clobbers `r11`, which is
    /// caller-saved and not an argument register in the System V ABI).
    pub fn call_abs(&mut self, addr: u64) {
        self.mov_ri64(R11, addr);
        self.call_r(R11);
    }

    /// Jumps to an absolute address: `movabs r11, addr; jmp r11` (13 bytes, clobbers `r11`).
    pub fn jmp_abs(&mut self, addr: u64) {
        self.mov_ri64(R11, addr);
        self.jmp_r(R11);
    }

    /// `jmp r64`
    pub fn jmp_r(&mut self, r: Gpr) {
        self.int_op(Size::S32, &[0xFF], 4, Rm::Reg(r.index()), 0);
    }

    /// `jmp qword [m]`
    pub fn jmp_m(&mut self, m: Mem) {
        self.int_op(Size::S32, &[0xFF], 4, Rm::Mem(m), 0);
    }

    /// Section 111B-P (`denc`): `[nop5;] mov eax, exitno; jmp rel32 l` written from one template: the bytes of `pad(5)` (with `nop`),
    /// `mov_ri(RAX, exitno)` and `jmp_label(l)`.
    pub fn exit_stub(&mut self, nop: bool, exitno: u32, l: Label) {
        let mut t = [0x0F, 0x1F, 0x44, 0x00, 0x00, 0xB8, 0, 0, 0, 0, 0xE9];
        t[6..10].copy_from_slice(&exitno.to_le_bytes());
        self.buf
            .extend_from_slice(if nop { &t[..] } else { &t[5..] });
        self.rel32(l, 0, 0);
    }

    /// `jmp rel32` to a label (always the 32-bit form).
    pub fn jmp_label(&mut self, l: Label) {
        self.b(0xE9);
        self.rel32(l, 0, 0);
        if let Some(f) = self.fixups.last_mut() {
            f.kind = 2;
        }
    }

    /// `jcc rel32` to a label (always the 32-bit form).
    pub fn jcc_label(&mut self, cc: Cond, l: Label) {
        self.b(0x0F);
        self.b(0x80 | cc as u8);
        self.rel32(l, 0, 0);
        if let Some(f) = self.fixups.last_mut() {
            f.kind = 1;
        }
    }

    // ---------------------------------------------------------------- SSE2 scalar double

    fn sse(&mut self, prefix: Option<u8>, w: bool, opc: &[u8], reg: u8, rm: Rm, trail: usize) {
        self.rm_op(prefix, w, opc, reg, rm, false, trail);
    }

    /// `movsd dst, src`
    pub fn movsd_rr(&mut self, dst: Xmm, src: Xmm) {
        self.sse(
            Some(0xF2),
            false,
            &[0x0F, 0x10],
            dst.index(),
            Rm::Reg(src.index()),
            0,
        );
    }

    /// `movsd dst, qword [m]`
    pub fn movsd_rm(&mut self, dst: Xmm, m: Mem) {
        self.sse(Some(0xF2), false, &[0x0F, 0x10], dst.index(), Rm::Mem(m), 0);
    }

    /// `movsd qword [m], src`
    pub fn movsd_mr(&mut self, m: Mem, src: Xmm) {
        self.sse(Some(0xF2), false, &[0x0F, 0x11], src.index(), Rm::Mem(m), 0);
    }

    /// `movaps dst, src` (whole-register copy, the preferred register-to-register move).
    pub fn movaps_rr(&mut self, dst: Xmm, src: Xmm) {
        self.sse(
            None,
            false,
            &[0x0F, 0x28],
            dst.index(),
            Rm::Reg(src.index()),
            0,
        );
    }

    /// `xorps dst, src` (`xorps x, x` is the zeroing idiom that breaks register dependencies).
    pub fn xorps_rr(&mut self, dst: Xmm, src: Xmm) {
        self.sse(
            None,
            false,
            &[0x0F, 0x57],
            dst.index(),
            Rm::Reg(src.index()),
            0,
        );
    }

    /// `movq dst_xmm, src_r64`
    pub fn movq_xr(&mut self, dst: Xmm, src: Gpr) {
        self.sse(
            Some(0x66),
            true,
            &[0x0F, 0x6E],
            dst.index(),
            Rm::Reg(src.index()),
            0,
        );
    }

    /// `movq dst_r64, src_xmm`
    pub fn movq_rx(&mut self, dst: Gpr, src: Xmm) {
        self.sse(
            Some(0x66),
            true,
            &[0x0F, 0x7E],
            src.index(),
            Rm::Reg(dst.index()),
            0,
        );
    }

    /// `addsd/subsd/mulsd/divsd/sqrtsd/minsd/maxsd dst, src`
    pub fn sse_rr(&mut self, op: SseOp, dst: Xmm, src: Xmm) {
        self.sse(
            Some(0xF2),
            false,
            &[0x0F, op as u8],
            dst.index(),
            Rm::Reg(src.index()),
            0,
        );
    }

    /// `addsd/subsd/mulsd/divsd/sqrtsd/minsd/maxsd dst, qword [m]`
    pub fn sse_rm(&mut self, op: SseOp, dst: Xmm, m: Mem) {
        self.sse(
            Some(0xF2),
            false,
            &[0x0F, op as u8],
            dst.index(),
            Rm::Mem(m),
            0,
        );
    }

    /// Emits 128-bit scalar VEX (`VEX.LIG.F2.0F.WIG op /r`) for `dst = src1 <op> rm`.
    /// Requires AVX: the caller must runtime-detect support (`is_x86_feature_detected!("avx")`).
    fn vex_sd(&mut self, op: SseOp, dst: Xmm, src1: Xmm, rm: Rm) {
        let d = dst.index();
        let v = src1.index();
        let (x, b) = match rm {
            Rm::Reg(n) => (0u8, n >> 3),
            Rm::Mem(m) if m.rip.is_some() => (0, 0),
            Rm::Mem(m) => (
                m.index.map_or(0, |(i, _)| i.index() >> 3),
                m.base.index() >> 3,
            ),
        };
        let r_inv = (!(d >> 3)) & 1;
        let vvvv = (!v) & 0x0F;
        if x == 0 && b == 0 {
            self.b(0xC5);
            self.b((r_inv << 7) | (vvvv << 3) | 3);
        } else {
            let x_inv = (!x) & 1;
            let b_inv = (!b) & 1;
            self.b(0xC4);
            self.b((r_inv << 7) | (x_inv << 6) | (b_inv << 5) | 1);
            self.b((vvvv << 3) | 3);
        }
        self.b(op as u8);
        let reg3 = (d & 7) << 3;
        match rm {
            Rm::Reg(n) => self.b(0xC0 | reg3 | (n & 7)),
            Rm::Mem(m) => self.modrm_mem(reg3, &m, 0),
        }
    }

    /// `vaddsd/vsubsd/vmulsd/vdivsd/vminsd/vmaxsd dst, src1, src2` (AVX 3-operand scalar double).
    pub fn vex_sd_rrr(&mut self, op: SseOp, dst: Xmm, src1: Xmm, src2: Xmm) {
        self.vex_sd(op, dst, src1, Rm::Reg(src2.index()));
    }

    /// `vaddsd/vsubsd/vmulsd/vdivsd/vminsd/vmaxsd dst, src1, qword [m]` (AVX 3-operand scalar double).
    pub fn vex_sd_rrm(&mut self, op: SseOp, dst: Xmm, src1: Xmm, m: Mem) {
        self.vex_sd(op, dst, src1, Rm::Mem(m));
    }

    /// Emits a 3-byte VEX instruction: `VEX.{L}.{pp}.{map}.W{w} op /r [imm8]`.
    #[allow(clippy::too_many_arguments)]
    fn vex3(
        &mut self,
        map: u8,
        w: u8,
        l: u8,
        pp: u8,
        reg: u8,
        vvvv_reg: u8,
        rm: Rm,
        op: u8,
        imm: Option<u8>,
    ) {
        let (x, b) = match rm {
            Rm::Reg(n) => (0u8, n >> 3),
            Rm::Mem(m) if m.rip.is_some() => (0, 0),
            Rm::Mem(m) => (
                m.index.map_or(0, |(i, _)| i.index() >> 3),
                m.base.index() >> 3,
            ),
        };
        let r_inv = (!(reg >> 3)) & 1;
        let x_inv = (!x) & 1;
        let b_inv = (!b) & 1;
        let vvvv = (!vvvv_reg) & 0x0F;
        self.b(0xC4);
        self.b((r_inv << 7) | (x_inv << 6) | (b_inv << 5) | (map & 0x1F));
        self.b(((w & 1) << 7) | (vvvv << 3) | ((l & 1) << 2) | (pp & 3));
        self.b(op);
        let reg3 = (reg & 7) << 3;
        match rm {
            Rm::Reg(n) => self.b(0xC0 | reg3 | (n & 7)),
            Rm::Mem(m) => self.modrm_mem(reg3, &m, 0),
        }
        if let Some(i) = imm {
            self.b(i);
        }
    }

    /// `vzeroupper` (`C5 F8 77`).
    pub fn vzeroupper(&mut self) {
        self.b(0xC5);
        self.b(0xF8);
        self.b(0x77);
    }

    /// `vaddpd/vsubpd/vmulpd/vdivpd/vminpd/vmaxpd ymm_dst, ymm_src1, ymm_src2` (AVX 256-bit packed double).
    pub fn vex_pd256_rrr(&mut self, op: SseOp, dst: Xmm, src1: Xmm, src2: Xmm) {
        self.vex3(
            1,
            0,
            1,
            1,
            dst.index(),
            src1.index(),
            Rm::Reg(src2.index()),
            op as u8,
            None,
        );
    }

    /// `vsqrtpd ymm_dst, ymm_src` (AVX 256-bit packed double sqrt).
    pub fn vsqrtpd256_rr(&mut self, dst: Xmm, src: Xmm) {
        self.vex3(1, 0, 1, 1, dst.index(), 0, Rm::Reg(src.index()), 0x51, None);
    }

    /// `vmovupd ymm_dst, ymmword [m]` (AVX 256-bit unaligned packed double load).
    pub fn vmovupd256_rm(&mut self, dst: Xmm, m: Mem) {
        self.vex3(1, 0, 1, 1, dst.index(), 0, Rm::Mem(m), 0x10, None);
    }

    /// `vmovupd ymmword [m], ymm_src` (AVX 256-bit unaligned packed 256-bit store).
    pub fn vmovupd256_mr(&mut self, m: Mem, src: Xmm) {
        self.vex3(1, 0, 1, 1, src.index(), 0, Rm::Mem(m), 0x11, None);
    }

    /// `vpaddq ymm_dst, ymm_src1, ymm_src2` (AVX2 256-bit packed i64 add).
    pub fn vpaddq256_rrr(&mut self, dst: Xmm, src1: Xmm, src2: Xmm) {
        self.vex3(
            1,
            0,
            1,
            1,
            dst.index(),
            src1.index(),
            Rm::Reg(src2.index()),
            0xD4,
            None,
        );
    }

    /// `vpaddq ymm_dst, ymm_src1, ymmword [m]` (AVX2 256-bit packed i64 add from memory).
    pub fn vpaddq256_rrm(&mut self, dst: Xmm, src1: Xmm, m: Mem) {
        self.vex3(
            1,
            0,
            1,
            1,
            dst.index(),
            src1.index(),
            Rm::Mem(m),
            0xD4,
            None,
        );
    }

    /// `vpaddq xmm_dst, xmm_src1, xmm_src2` (AVX 128-bit packed i64 add).
    pub fn vpaddq128_rrr(&mut self, dst: Xmm, src1: Xmm, src2: Xmm) {
        self.vex3(
            1,
            0,
            0,
            1,
            dst.index(),
            src1.index(),
            Rm::Reg(src2.index()),
            0xD4,
            None,
        );
    }

    /// `vbroadcastsd ymm_dst, xmm_src` (AVX2).
    pub fn vbroadcastsd256_rr(&mut self, dst: Xmm, src: Xmm) {
        self.vex3(2, 0, 1, 1, dst.index(), 0, Rm::Reg(src.index()), 0x19, None);
    }

    /// `vbroadcastsd ymm_dst, qword [m]` (AVX).
    pub fn vbroadcastsd256_rm(&mut self, dst: Xmm, m: Mem) {
        self.vex3(2, 0, 1, 1, dst.index(), 0, Rm::Mem(m), 0x19, None);
    }

    /// `vpermq ymm_dst, ymm_src, imm8` (AVX2).
    pub fn vpermq256_rri(&mut self, dst: Xmm, src: Xmm, imm: u8) {
        self.vex3(
            3,
            1,
            1,
            1,
            dst.index(),
            0,
            Rm::Reg(src.index()),
            0x00,
            Some(imm),
        );
    }

    /// `vcvtsi2sd xmm_dst, xmm_src1, r64` (AVX 64-bit int to double).
    pub fn vcvtsi2sd64_rrr(&mut self, dst: Xmm, src1: Xmm, gpr: Gpr) {
        self.vex3(
            1,
            1,
            0,
            3,
            dst.index(),
            src1.index(),
            Rm::Reg(gpr.index()),
            0x2A,
            None,
        );
    }

    /// `vunpcklpd xmm_dst, xmm_src1, xmm_src2` (AVX 128-bit).
    pub fn vunpcklpd128_rrr(&mut self, dst: Xmm, src1: Xmm, src2: Xmm) {
        self.vex3(
            1,
            0,
            0,
            1,
            dst.index(),
            src1.index(),
            Rm::Reg(src2.index()),
            0x14,
            None,
        );
    }

    /// `vunpckhpd xmm_dst, xmm_src1, xmm_src2` (AVX 128-bit).
    pub fn vunpckhpd128_rrr(&mut self, dst: Xmm, src1: Xmm, src2: Xmm) {
        self.vex3(
            1,
            0,
            0,
            1,
            dst.index(),
            src1.index(),
            Rm::Reg(src2.index()),
            0x15,
            None,
        );
    }

    /// `vinsertf128 ymm_dst, ymm_src1, xmm_src2, imm8` (AVX).
    pub fn vinsertf128_rrri(&mut self, dst: Xmm, src1: Xmm, src2: Xmm, imm: u8) {
        self.vex3(
            3,
            0,
            1,
            1,
            dst.index(),
            src1.index(),
            Rm::Reg(src2.index()),
            0x18,
            Some(imm),
        );
    }

    /// `vextractf128 xmm_dst, ymm_src, imm8` (AVX; Op/En = MR: `src` in ModRM.reg, `dst` in ModRM.rm).
    pub fn vextractf128_rri(&mut self, dst: Xmm, src: Xmm, imm: u8) {
        self.vex3(
            3,
            0,
            1,
            1,
            src.index(),
            0,
            Rm::Reg(dst.index()),
            0x19,
            Some(imm),
        );
    }

    /// `vxorpd ymm_dst, ymm_src1, ymm_src2` (AVX 256-bit).
    pub fn vxorpd256_rrr(&mut self, dst: Xmm, src1: Xmm, src2: Xmm) {
        self.vex3(
            1,
            0,
            1,
            1,
            dst.index(),
            src1.index(),
            Rm::Reg(src2.index()),
            0x57,
            None,
        );
    }

    /// `vandpd ymm_dst, ymm_src1, ymm_src2` (AVX 256-bit).
    pub fn vandpd256_rrr(&mut self, dst: Xmm, src1: Xmm, src2: Xmm) {
        self.vex3(
            1,
            0,
            1,
            1,
            dst.index(),
            src1.index(),
            Rm::Reg(src2.index()),
            0x54,
            None,
        );
    }

    /// `vpcmpgtq ymm_dst, ymm_src1, ymm_src2` (AVX2 256-bit signed 64-bit `src1 > src2`: `VEX.256.66.0F38.WIG 37 /r`).
    pub fn vpcmpgtq256_rrr(&mut self, dst: Xmm, src1: Xmm, src2: Xmm) {
        self.vex3(
            2,
            0,
            1,
            1,
            dst.index(),
            src1.index(),
            Rm::Reg(src2.index()),
            0x37,
            None,
        );
    }

    /// `vmovmskpd dst_gpr, ymm_src` (AVX 256-bit sign-bit mask of 4 qwords: `VEX.256.66.0F.WIG 50 /r`).
    pub fn vmovmskpd256_rr(&mut self, dst: Gpr, src: Xmm) {
        self.vex3(1, 0, 1, 1, dst.index(), 0, Rm::Reg(src.index()), 0x50, None);
    }

    /// `vcmppd ymm_dst, ymm_src1, ymm_src2, imm8` (AVX 256-bit packed double compare: `VEX.256.66.0F.WIG C2 /r ib`).
    pub fn vcmppd256_rrri(&mut self, dst: Xmm, src1: Xmm, src2: Xmm, imm: u8) {
        self.vex3(
            1,
            0,
            1,
            1,
            dst.index(),
            src1.index(),
            Rm::Reg(src2.index()),
            0xC2,
            Some(imm),
        );
    }

    /// `ucomisd a, b`
    pub fn ucomisd_rr(&mut self, a: Xmm, b: Xmm) {
        self.sse(
            Some(0x66),
            false,
            &[0x0F, 0x2E],
            a.index(),
            Rm::Reg(b.index()),
            0,
        );
    }

    /// `ucomisd a, qword [m]`
    pub fn ucomisd_rm(&mut self, a: Xmm, m: Mem) {
        self.sse(Some(0x66), false, &[0x0F, 0x2E], a.index(), Rm::Mem(m), 0);
    }

    /// `cvtsi2sd dst, src` (32- or 64-bit integer source).
    pub fn cvtsi2sd_rr(&mut self, size: Size, dst: Xmm, src: Gpr) {
        self.sse(
            Some(0xF2),
            size == Size::S64,
            &[0x0F, 0x2A],
            dst.index(),
            Rm::Reg(src.index()),
            0,
        );
    }

    /// `cvtsi2sd dst, dword/qword [m]`
    pub fn cvtsi2sd_rm(&mut self, size: Size, dst: Xmm, m: Mem) {
        self.sse(
            Some(0xF2),
            size == Size::S64,
            &[0x0F, 0x2A],
            dst.index(),
            Rm::Mem(m),
            0,
        );
    }

    /// `cvttsd2si dst, src` (truncating conversion to a 32- or 64-bit integer).
    pub fn cvttsd2si(&mut self, size: Size, dst: Gpr, src: Xmm) {
        self.sse(
            Some(0xF2),
            size == Size::S64,
            &[0x0F, 0x2C],
            dst.index(),
            Rm::Reg(src.index()),
            0,
        );
    }

    /// `andpd/andnpd/xorpd dst, src`
    pub fn logic_rr(&mut self, op: SseLogic, dst: Xmm, src: Xmm) {
        self.sse(
            Some(0x66),
            false,
            &[0x0F, op as u8],
            dst.index(),
            Rm::Reg(src.index()),
            0,
        );
    }

    /// `andpd/andnpd/xorpd dst, xmmword [m]` (the memory operand must be 16-byte aligned at run time).
    pub fn logic_rm(&mut self, op: SseLogic, dst: Xmm, m: Mem) {
        self.sse(
            Some(0x66),
            false,
            &[0x0F, op as u8],
            dst.index(),
            Rm::Mem(m),
            0,
        );
    }

    /// `roundsd dst, src, mode`. Requires SSE4.1: the caller must runtime-detect support
    /// (`is_x86_feature_detected!("sse4.1")`) before executing code containing this instruction.
    pub fn roundsd_rr(&mut self, dst: Xmm, src: Xmm, mode: u8) {
        self.sse(
            Some(0x66),
            false,
            &[0x0F, 0x3A, 0x0B],
            dst.index(),
            Rm::Reg(src.index()),
            1,
        );
        self.b(mode);
    }

    /// `roundsd dst, qword [m], mode`. Requires SSE4.1, see [`Assembler::roundsd_rr`].
    pub fn roundsd_rm(&mut self, dst: Xmm, m: Mem, mode: u8) {
        self.sse(
            Some(0x66),
            false,
            &[0x0F, 0x3A, 0x0B],
            dst.index(),
            Rm::Mem(m),
            1,
        );
        self.b(mode);
    }
}
