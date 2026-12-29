//! Section 141C (docs/JIT_TRACE.md): the v3 recorder's coverage beyond the 138P / 140I subset, in LuaJIT's structure (`lj_record.c`
//! `rec_call_setup` / `lj_record_ret` / `rec_tnew` / `lj_record_idx` stores, `lj_ffrecord.c` fast functions):
//!
//! * calls: a Lua callee with any argument / result count (`B == 0` reads the `top` a multi-result producer left, `C == 0` leaves one),
//!   the light C functions with a recorded fast path (`math.sqrt abs floor ceil min max sin cos exp log`, `setmetatable`), tail calls
//!   of Lua and C functions from inlined frames (the frame is replaced / popped), the returns of inlined frames with any count;
//! * the ends of straight traces (function-entry and continuation roots, and loop roots at a C call they cannot record): an always-taken
//!   exit before the bytecode (the old recorder's `end_exit` / `stitch` rules and minimums);
//! * `UNM NOT LEN MOD IDIV POW` and the integer bit operations, `SETUPVAL` (with the upvalue barrier), the backward `JMP` that closes a
//!   `while` loop at the head;
//! * stores and allocations: `NEWTABLE` (`TNEW`, the class-A helper: refuses when the collector would step), `SETFIELD` (an existing key:
//!   `HREFK` + `HSTORE`; an absent one: `NEWREF` + `HSTORE`), `SETI` / `SETTABLE` into the array part (`AREF` + `ASTORE`), `SETLIST` into a
//!   table this trace allocated; `__newindex` is excluded by the metatable's absence flag (or no metatable), the table barrier (`TBAR`) is
//!   left out for tables this trace allocated and for values that are not collectable.

use super::*;
use crate::tr3::call;
use rn_core::meta::Tm;

/// The most values one call or return moves.
const MAXV: usize = 16;

impl Rec3 {
    /// The number of values from register `from` of the current frame to the `top` a producer left (`None`: no producer).
    fn to_top(&self, from: u32) -> Option<u32> {
        let f = self.frames[self.depth].base + from;
        (self.top_in != 0 && self.top_in >= f).then(|| self.top_in - f)
    }

    /// Ends a straight trace before the current bytecode (an always-taken exit with its snapshot) when the head allows it and the
    /// recording is long enough (`stitch`: at a C call; else a return / tail call of the root frame); otherwise `Nyi`.
    pub(super) fn end_or_nyi(&mut self, stitch: bool) {
        let ok = if stitch {
            self.stitch_min != 0 && self.nbc > self.stitch_min
        } else {
            self.kind != KIND_LOOP && self.nbc > self.end_min
        };
        if !ok {
            // (a root that ends too short is the old recorder's `FnShort` too: no fallback; a C call it may know: fallback)
            self.abort(
                if !stitch && self.kind != KIND_LOOP && self.kind != KIND_SIDE {
                    Ab::Short
                } else {
                    Ab::Nyi
                },
            );
            return;
        }
        // (the snapshot of the bytecode: the state before it; the budget charges the steps the trace executed)
        self.snap_pending = true;
        self.snapshot();
        if !self.active {
            return;
        }
        self.ir.at_mut(self.budget_ref).op1 = self.fetched as u16;
        self.cost = self.fetched;
        self.looped = false;
        self.stitched = stitch;
        self.closed = true;
        self.active = false;
    }

    /// 141C: the cell of the traced loop head at `pc` of the root prototype `p` (`None`: not a head, or no trace there).
    pub(super) fn traced_cell(&mut self, st: &mut State, p: &Proto, pc: u32) -> Option<u64> {
        use crate::tr::cache;
        let pr = cache::proto_ref(p)?;
        if cache::head_traced(st, pr, pc) != Some(true) {
            return None;
        }
        let am = cache::active_member(st, pr);
        cache::with_tr(st, pr, |tp| {
            tp.head_index_in(pc, am)
                .map(|i| &tp.head(i).cell as *const std::cell::Cell<usize> as u64)
        })
        .flatten()
    }

    /// 141C: a side trace ends at `pc` (the state before it: its snapshot) with a link through `cell`.
    pub(super) fn end_link(&mut self, pc: u32, cell: u64) {
        if why_on() {
            // SAFETY: the cell is a live head cell (`traced_cell`).
            let entry = unsafe { (*(cell as *const std::cell::Cell<usize>)).get() };
            eprintln!(
                "[v3] link at pc {pc} cell {cell:#x} -> {entry:#x} vframes {} nbc {}",
                self.vdepth, self.nbc
            );
        }
        self.cur_pc = pc;
        self.fetched = self.cost;
        self.top_in = 0;
        self.snap_pending = true;
        self.snapshot();
        if !self.active {
            return;
        }
        self.ir.at_mut(self.budget_ref).op1 = self.cost as u16;
        self.looped = false;
        self.link_cell = cell;
        self.closed = true;
        self.active = false;
    }

    /// The loop closes at the head (the integer `FORLOOP` or a backward `JMP`): the budget, the writeback snapshot.
    pub(super) fn close_loop(&mut self) {
        self.ir.at_mut(self.budget_ref).op1 = self.cost as u16;
        self.cur_pc = self.head_pc;
        let ns = self.nslots();
        if !self.sn.has_room(ns, 0) {
            self.abort(Ab::Full);
            return;
        }
        self.sn.add(
            &mut self.ir,
            &self.slot,
            &self.written,
            ns,
            self.head_pc,
            &[],
            false,
        );
        self.fetched = self.cost;
        self.top_in = 0;
        self.note_snap();
        self.looped = true;
        self.closed = true;
        self.active = false;
    }

    /// 143I: a loop closed by a backward `JMP` (a `while` / `repeat` loop) or at a head at its `FORLOOP`: the close, then DCE and 141L's loop
    /// pass as at a `FORLOOP` close (without the `for` facts: no bounds-check hoisting). The rolled loop of 141C kept the slot traffic of
    /// every iteration (mandelbrot's `while` loop: twice the instructions of the old core).
    pub(super) fn close_loop_opt(&mut self, p: &Proto, base: u32) {
        let lopt = mode() == 1
            && crate::tr3::loop_::enabled()
            && crate::tr3::loop_::while_enabled()
            && self.kind != KIND_SIDE;
        if lopt {
            crate::tr3::loop_::purge_dead(p, self.head_pc, base, &mut self.slot);
        }
        self.close_loop();
        if lopt && self.closed && self.why == Ab::None {
            let ns = self.nslots();
            crate::tr3::loop_::optimize(
                &mut self.ir,
                &mut self.sn,
                &self.slot,
                ns,
                &mut self.meta,
                None,
            );
        }
    }

    /// Writes `vals` to the registers from `dst` of the current frame, nil-filled to `want` (`-1`: all of them, and `top` after them).
    fn place(&mut self, dst: u32, vals: &[TRef], want: i32) {
        // (MUTANT `v3_nres_fill_skip`: the registers beyond the values are not nil-filled)
        let n = if want < 0
            || (crate::tr::mutants::active("v3_nres_fill_skip") && want as usize > vals.len())
        {
            vals.len()
        } else {
            want as usize
        };
        for j in 0..n {
            let v = vals.get(j).copied().unwrap_or(tref(REF_NIL, T_NIL));
            self.wr(dst + j as u32, v);
        }
        if want < 0 {
            self.top = self.frames[self.depth].base + dst + vals.len() as u32;
        }
    }

    /// The inlined frame returns `vals` to its caller.
    fn pop_frame(&mut self, vals: &[TRef]) {
        if self.depth == 1 && self.vdepth >= 1 {
            // 142C: a side trace that started in the virtual frames of its exit does not return into the root frame (measured failing on
            // cd: a wrong `motion` argument later, not found; docs/JIT_TRACE.md 142C): the old recorder records it
            self.abort(Ab::Nyi);
            return;
        }
        let cf = self.frames[self.depth];
        for s in cf.base - 1..cf.base + cf.maxstack {
            *ixm!(self.slot[..], s) = 0;
        }
        self.depth -= 1;
        self.vdepth = self.vdepth.min(self.depth);
        self.place(cf.ret_a, vals, cf.nres);
    }

    /// `CALL` / `TAILCALL A B C`.
    pub(super) fn rec_call(&mut self, st: &mut State, idx: usize, i: Instruction, tail: bool) {
        let f = self.frames[self.depth];
        let (a, b, c) = (i.a(), i.b(), i.c());
        let fslot = f.base + a;
        let nargs = if b == 0 {
            match self.to_top(a + 1) {
                Some(n) => n,
                None => {
                    self.abort(Ab::Nyi);
                    return;
                }
            }
        } else {
            b - 1
        };
        if nargs as usize > MAXV {
            self.abort(Ab::Nyi);
            return;
        }
        let fv = self.val(st, fslot);
        if tail && self.depth == 0 {
            // the root frame's tail call ends the root function: the end of a function or continuation root (142C: a side trace replaces
            // its root frame and goes on in the callee)
            if !self.tailf(st, a, nargs, i.k() != 0) {
                self.end_or_nyi(false);
            }
            return;
        }
        if let Some(callee) = fv.as_lclosure() {
            let cp = callee.proto();
            if cp.is_vararg() || (!tail && self.depth + 1 >= MAX_FRAMES) {
                self.abort(Ab::Nyi);
                return;
            }
            let Some((clow, csi)) = self.low_of(st, &cp) else {
                self.abort(Ab::Nyi);
                return;
            };
            let fr = self.rd(st, a);
            let kp = tref_ref(self.ir.kgc(&*cp as *const Proto as u64, T_P64));
            self.guard(EQREF, T_INT, tref_ref(fr), kp);
            let ms = u32::from(cp.maxstacksize);
            let np = u32::from(cp.numparams);
            if tail {
                // the callee replaces the frame: its function and arguments move down to the frame's function slot
                let mut args = [0 as TRef; MAXV];
                for j in 0..nargs {
                    args[j as usize] = ix!(self.slot[..], fslot + 1 + j);
                }
                // (MUTANT `v3_tail_args_swap`: the first two arguments change places)
                if nargs >= 2 && crate::tr::mutants::active("v3_tail_args_swap") {
                    args.swap(0, 1);
                }
                let base = f.base;
                if base + ms + 1 >= MAX_SLOTS as u32 {
                    self.abort(Ab::Full);
                    return;
                }
                for s in base..base + f.maxstack.max(ms) {
                    *ixm!(self.slot[..], s) = 0;
                }
                *ixm!(self.slot[..], base - 1) = fr | TREF_FRAME;
                self.written.set(base - 1);
                for j in 0..nargs.max(np) {
                    let v = if j < nargs {
                        args[j as usize]
                    } else {
                        tref(REF_NIL, T_NIL)
                    };
                    *ixm!(self.slot[..], base + j) = v;
                    self.written.set(base + j);
                }
                // (142C: the replaced frame is no virtual frame of the side's start any more)
                self.vdepth = self.vdepth.min(self.depth - 1);
                self.frames[self.depth] = Frame3 {
                    base,
                    proto: &*cp as *const Proto as usize,
                    cl: fr,
                    maxstack: ms,
                    low: clow,
                    si: csi,
                    tail: true,
                    ..f
                };
                self.extent = self.extent.max(base + ms);
                return;
            }
            let nb = fslot + 1;
            if nb + ms + 1 >= MAX_SLOTS as u32 {
                self.abort(Ab::Full);
                return;
            }
            *ixm!(self.slot[..], fslot) = fr | TREF_FRAME;
            self.written.set(fslot);
            for r in nargs..ms {
                let s = nb + r;
                *ixm!(self.slot[..], s) = if r < np { tref(REF_NIL, T_NIL) } else { 0 };
                if r < np {
                    self.written.set(s);
                }
            }
            self.depth += 1;
            self.frames[self.depth] = Frame3 {
                base: nb,
                proto: &*cp as *const Proto as usize,
                cl: fr,
                call_pc: idx as u32,
                ret_a: a,
                nres: c as i32 - 1,
                maxstack: ms,
                low: clow,
                si: csi,
                tail: false,
            };
            self.extent = self.extent.max(nb + ms);
            self.maxdepth = self.maxdepth.max(self.depth as u32);
            return;
        }
        if fv.tag() != LUA_VLCF {
            self.abort(Ab::Nyi);
            return;
        }
        let addr = fv.as_native().map_or(0, |p| p as usize);
        if self.libcall(st, a, addr, nargs, c as i32 - 1, tail) {
            return;
        }
        if !self.ffunc_known(addr, nargs) {
            // a C function without a recorded fast path: the trace ends before the call (stitching), or the recording stops
            self.stitch_at = (f.proto, idx as u32 + 1);
            self.end_or_nyi(true);
            return;
        }
        if addr == rn_std::lib_base::jit_select_addr() {
            self.select(st, a, nargs, c as i32 - 1, tail);
            return;
        }
        let mut res = [0 as TRef; 2];
        let n = self.ffunc(st, a, addr, nargs, &mut res);
        if !self.active {
            return;
        }
        if tail {
            self.pop_frame(&res[..n]);
        } else {
            self.place(a, &res[..n], c as i32 - 1);
        }
    }

    /// `select(n, ...)` (LuaJIT `recff_select`): `n` an integer (its observed value guarded) or the string `"#"` (a constant); the results are
    /// the arguments from the `n`-th on, or their count.
    fn select(&mut self, st: &mut State, a: u32, nargs: u32, want: i32, tail: bool) {
        let addr = rn_std::lib_base::jit_select_addr();
        let fr = self.rd(st, a);
        let kf = tref_ref(self.ir.kptr(addr as u64));
        self.guard(EQ, T_CFN, tref_ref(fr), kf);
        let base = self.frames[self.depth].base;
        let nv = self.val(st, base + a + 1);
        let x = self.rd(st, a + 1);
        let mut res = [0 as TRef; MAXV];
        let n = match (tref_t(x), nv.as_int()) {
            (T_INT, Some(k)) if k >= 1 && k <= i64::from(nargs) => {
                let kk = tref_ref(self.ir.kint(k as i32));
                if !is_k(tref_ref(x)) {
                    self.guard(EQ, T_INT, tref_ref(x), kk);
                }
                let k = k as u32;
                for j in k..nargs {
                    res[(j - k) as usize] = self.rd(st, a + 1 + j);
                }
                nargs - k
            }
            (T_STR, _)
                if nv.as_strref().is_some_and(|s| s.get().as_bytes() == b"#")
                    && !nv.is_long_string() =>
            {
                // (the string is guarded by identity when it is not a constant)
                let ks = tref_ref(self.ir.kgc(nv.as_gc().map_or(0, |p| p as u64), T_STR));
                if tref_ref(x) != ks {
                    self.guard(EQ, T_STR, tref_ref(x), ks);
                }
                res[0] = self.ir.kint(nargs as i32 - 1);
                1
            }
            _ => {
                self.abort(Ab::Nyi);
                return;
            }
        };
        if !self.active {
            return;
        }
        if tail {
            self.pop_frame(&res[..n as usize]);
        } else {
            self.place(a, &res[..n as usize], want);
        }
    }

    /// Is `addr` a C function with a recorded fast path for `nargs` arguments?
    fn ffunc_known(&self, addr: usize, nargs: u32) -> bool {
        use rn_core::jit_hooks::intr as I;
        match rn_core::jit_hooks::intrinsic_of(addr) {
            Some(I::MIN | I::MAX) => nargs >= 2,
            Some(I::SQRT | I::ABS | I::FLOOR | I::CEIL | I::SIN | I::COS | I::EXP | I::LOG) => {
                nargs == 1
            }
            Some(_) => false,
            None => {
                addr != 0
                    && ((addr == rn_std::lib_base::jit_setmt_addr() && nargs == 2)
                        || (addr == rn_std::lib_base::jit_select_addr() && nargs >= 1))
            }
        }
    }

    /// A number operand as a float (`CONV` of an integer); stops on another type.
    fn num(&mut self, x: TRef) -> TRef {
        match tref_t(x) {
            T_NUM => x,
            T_INT => self.ir.emit(CONV, T_NUM, tref_ref(x), 0),
            _ => {
                self.abort(Ab::Type);
                x
            }
        }
    }

    /// A call of the pure helper `cid` on one or two operands.
    fn calln(&mut self, cid: u16, t: u8, x: TRef, y: Option<TRef>) -> TRef {
        let args = match y {
            Some(y) => tref_ref(self.ir.emit(CARG, T_NIL, tref_ref(x), tref_ref(y))),
            None => tref_ref(x),
        };
        self.ir.emit(CALLN, t, args, u32::from(cid))
    }

    /// The fast path of the C function `addr` called at register `a` with `nargs` arguments (LuaJIT `lj_ffrecord.c`): the callee's
    /// identity guard, the operation, the results in `out`; returns their number.
    fn ffunc(
        &mut self,
        st: &mut State,
        a: u32,
        addr: usize,
        nargs: u32,
        out: &mut [TRef; 2],
    ) -> usize {
        use rn_core::jit_hooks::intr as I;
        let fr = self.rd(st, a);
        let kf = tref_ref(self.ir.kptr(addr as u64));
        self.guard(EQ, T_CFN, tref_ref(fr), kf);
        let base = self.frames[self.depth].base;
        let x = self.rd(st, a + 1);
        let vx = self.val(st, base + a + 1);
        if !self.active {
            return 0;
        }
        let kind = rn_core::jit_hooks::intrinsic_of(addr);
        if kind.is_none() {
            // `setmetatable(t, mt)`: what the C function checks and that can change is checked by the helper (a protected old metatable, a
            // `__gc` in the new one: it does nothing, the guard exits and the interpreter runs the call); refused now if it already fails
            let mv = self.val(st, base + a + 2);
            let Some(tbl) = vx.as_table() else {
                self.abort(Ab::Nyi);
                return 0;
            };
            let heap = &st.g().heap;
            if tbl
                .metatable()
                .is_some_and(|old| crate::tr::asm::setmt_protected(heap, old))
            {
                self.abort(Ab::Nyi);
                return 0;
            }
            let m = self.rd(st, a + 2);
            let mr = match (mv.as_table(), tref_t(m)) {
                (Some(mt), T_TAB) if st.g().heap.fast_tm(Some(mt), Tm::Gc).is_none() => tref_ref(m),
                (None, T_NIL) => tref_ref(self.ir.knull(T_TAB)),
                _ => {
                    self.abort(Ab::Nyi);
                    return 0;
                }
            };
            if tref_t(x) != T_TAB {
                self.abort(Ab::Nyi);
                return 0;
            }
            self.guard(FSTORE, T_NIL, tref_ref(x), mr);
            out[0] = x;
            return 1;
        }
        let tx = tref_t(x);
        if tx != T_INT && tx != T_NUM {
            self.abort(Ab::Type);
            return 0;
        }
        let r = match kind.unwrap_or(0) {
            I::SQRT => {
                let xf = self.num(x);
                self.ir.emit(FSQRT, T_NUM, tref_ref(xf), 0)
            }
            I::SIN | I::COS | I::EXP | I::LOG => {
                let xf = self.num(x);
                let cid = match kind.unwrap_or(0) {
                    I::SIN => call::CI_SIN,
                    I::COS => call::CI_COS,
                    I::EXP => call::CI_EXP,
                    _ => call::CI_LOG,
                };
                self.calln(cid, T_NUM, xf, None)
            }
            I::ABS if tx == T_NUM => self.ir.emit(ABS, T_NUM, tref_ref(x), 0),
            I::ABS => {
                // `wrapping_abs`: the observed sign is guarded
                let z = tref_ref(self.ir.kint(0));
                if vx.as_int().unwrap_or(0) >= 0 {
                    self.guard(GE, T_INT, tref_ref(x), z);
                    x
                } else {
                    self.guard(LT, T_INT, tref_ref(x), z);
                    self.ir.emit(NEG, T_INT, tref_ref(x), 0)
                }
            }
            I::FLOOR | I::CEIL if tx == T_INT => x,
            I::FLOOR | I::CEIL => {
                let fv = vx.as_float().unwrap_or(f64::NAN);
                let obs = if kind == Some(I::FLOOR) {
                    fv.floor()
                } else {
                    fv.ceil()
                };
                // (`pushnumint` pushes a float when the result does not fit an integer: not recorded)
                if !(obs >= -9.223_372_036_854_776e18 && obs < 9.223_372_036_854_776e18) {
                    self.abort(Ab::Nyi);
                    return 0;
                }
                let fl = if kind == Some(I::FLOOR) {
                    self.calln(call::CI_FLOOR, T_NUM, x, None)
                } else {
                    // ceil(x) = -floor(-x), exactly
                    let n = self.ir.emit(NEG, T_NUM, tref_ref(x), 0);
                    let q = self.calln(call::CI_FLOOR, T_NUM, n, None);
                    self.ir.emit(NEG, T_NUM, tref_ref(q), 0)
                };
                self.guard(TOINT, T_INT, tref_ref(fl), 0)
            }
            _ => {
                // `min` / `max` pairwise from the first argument (`math_min`: `imin` starts there); one type throughout
                let mut acc = (x, vx);
                for k in 2..=nargs {
                    let y = self.rd(st, a + k);
                    let vy = self.val(st, base + a + k);
                    if tref_t(y) != tx || !self.active {
                        self.abort(Ab::Nyi);
                        return 0;
                    }
                    let min = kind == Some(I::MIN);
                    if tx == T_NUM {
                        // Lua: min = (b < a) ? b : a, max = (a < b) ? b : a: `minsd b, a` / `maxsd b, a`
                        // (MUTANT `v3_minmax_swap`: the operands change places)
                        let (p, q) = if crate::tr::mutants::active("v3_minmax_swap") {
                            (acc.0, y)
                        } else {
                            (y, acc.0)
                        };
                        let r = self.ir.emit(
                            if min { MIN } else { MAX },
                            T_NUM,
                            tref_ref(p),
                            tref_ref(q),
                        );
                        let (fa, fb) = (
                            acc.1.as_float().unwrap_or(f64::NAN),
                            vy.as_float().unwrap_or(f64::NAN),
                        );
                        let take_b = if min { fb < fa } else { fa < fb };
                        acc = (r, if take_b { vy } else { acc.1 });
                    } else {
                        let (xi, yi) = (acc.1.as_int().unwrap_or(0), vy.as_int().unwrap_or(0));
                        let take_b = if min { yi < xi } else { xi < yi };
                        let (lo, hi) = if min { (y, acc.0) } else { (acc.0, y) };
                        if take_b {
                            self.guard(LT, T_INT, tref_ref(lo), tref_ref(hi));
                            acc = (y, vy);
                        } else {
                            self.guard(GE, T_INT, tref_ref(lo), tref_ref(hi));
                        }
                    }
                }
                acc.0
            }
        };
        out[0] = r;
        1
    }

    /// `RETURN A B` / `RETURN0` / `RETURN1 A` (`B`: the count + 1, 0 = to `top`).
    pub(super) fn rec_ret(&mut self, st: &mut State, i: Instruction, n: Option<u32>) {
        if self.depth == 0 {
            if !self.retf(st, i, n) {
                self.end_or_nyi(false);
            }
            return;
        }
        let a = i.a();
        let n = match n {
            Some(n) => n,
            None => match self.to_top(a) {
                Some(n) => n,
                None => {
                    self.abort(Ab::Nyi);
                    return;
                }
            },
        };
        if n as usize > MAXV {
            self.abort(Ab::Nyi);
            return;
        }
        let mut vals = [0 as TRef; MAXV];
        for j in 0..n {
            vals[j as usize] = self.rd(st, a + j);
        }
        if !self.active {
            return;
        }
        self.pop_frame(&vals[..n as usize]);
    }

    /// 142C: the `RETURN` of a side trace's root frame into its Lua caller (LuaJIT `lj_record_ret` below the start frame; the old recorder's
    /// `RETF`): the `RETF` guard (snapshot: before the `RETURN`), then the recording goes on in the caller, whose base is `A + 1` slots lower
    /// (`A` of the caller's `CALL`): the trace slots are renumbered (the returning frame's are gone, the caller's are read with `SLOAD`
    /// again), the results land in the caller's registers. False: not here (not a side trace, below a lazy-aware parent, a C caller, a
    /// frame not called by a `CALL` of this interpreter loop, a metamethod frame): the root's return ends the trace as before.
    fn retf(&mut self, st: &mut State, i: Instruction, n: Option<u32>) -> bool {
        if self.kind != KIND_SIDE || self.no_link || self.nretf >= MAX_RETF || off(1) {
            return false;
        }
        let ci = st.ci();
        let Some(c) = ci.previous() else {
            return false;
        };
        let Some(ccl) = st.ci_lclosure(c) else {
            return false;
        };
        let cp = ccl.proto();
        let code = cp.code();
        let spc = c.r().savedpc;
        let idx = (spc as usize).wrapping_sub(code.as_ptr() as usize) / 4;
        if spc < code.as_ptr() || idx == 0 || idx > code.len() {
            return false;
        }
        let call = Instruction(code[idx - 1]);
        if call.opcode() != Some(OpCode::Call) {
            return false;
        }
        let ca = call.a();
        if c.r().func.0 + 1 + ca as usize != ci.r().func.0 || ca + 1 > 0xFF {
            return false;
        }
        let want = call.c() as i32 - 1;
        if ci.r().callstatus & crate::tr::ir::RETF_CS_MASK != (want + 1) as u32 {
            return false;
        }
        let a = i.a();
        let Some(n) = n.or_else(|| self.to_top(a)) else {
            return false;
        };
        if n as usize > MAXV {
            return false;
        }
        let Some((low, si)) = self.low_of(st, &cp) else {
            return false;
        };
        let mut vals = [0 as TRef; MAXV];
        for j in 0..n {
            vals[j as usize] = self.rd(st, a + j);
        }
        if !self.active {
            return true;
        }
        // the VM's hook follows the recording into the caller (its validation's root)
        if !rn_core::jit_hooks::rec_reroot(st, c) {
            self.abort(Ab::Nyi);
            return true;
        }
        let kpc = tref_ref(self.ir.kptr(spc as u64));
        let kb = tref_ref(
            self.ir
                .kint((want + 1) | (ca as i32 + 1) << 8 | i32::from(i.k() != 0) << 16),
        );
        self.guard(RETF, T_INT, kpc, kb);
        if !self.active {
            return true;
        }
        // the caller's frame is the root frame from here on
        self.root_abs -= ca as usize + 1;
        self.frames[0] = Frame3 {
            base: 1,
            proto: &*cp as *const Proto as usize,
            cl: 0,
            call_pc: 0,
            ret_a: 0,
            maxstack: u32::from(cp.maxstacksize),
            low,
            si,
            nres: 1,
            tail: false,
        };
        self.slot.fill(0);
        self.written.clear_all();
        *ixm!(self.ir.chain, SLOAD) = 0;
        self.head_pc = u32::MAX;
        self.back_at = u32::MAX;
        self.vdepth = 0;
        self.nretf += 1;
        self.extent = self.extent.max(1 + u32::from(cp.maxstacksize));
        self.place(ca, &vals[..n as usize], want);
        true
    }

    /// 142C: a tail call of a Lua function from a side trace's root frame (the old recorder's `TAILF`): the callee proto guarded, `TAILF`, the
    /// arguments become the callee's registers (same base), and the recording goes on in the callee as the root frame. False: not here (not
    /// a side trace, below a lazy-aware parent, `k` set, a C function or a vararg callee).
    fn tailf(&mut self, st: &mut State, a: u32, nargs: u32, k: bool) -> bool {
        if self.kind != KIND_SIDE || self.no_link || k || self.nretf >= MAX_RETF || off(2) {
            return false;
        }
        let f = self.frames[0];
        let Some(callee) = self.val(st, f.base + a).as_lclosure() else {
            return false;
        };
        let cp = callee.proto();
        if cp.is_vararg() {
            return false;
        }
        let (ms, np) = (u32::from(cp.maxstacksize), u32::from(cp.numparams));
        if 2 + ms.max(f.maxstack) >= MAX_SLOTS as u32 {
            return false;
        }
        let Some((clow, csi)) = self.low_of(st, &cp) else {
            return false;
        };
        let fr = self.rd(st, a);
        let kp = tref_ref(self.ir.kgc(&*cp as *const Proto as u64, T_P64));
        self.guard(EQREF, T_INT, tref_ref(fr), kp);
        let mut args = [0 as TRef; MAXV];
        for j in 0..nargs {
            args[j as usize] = self.rd(st, a + 1 + j);
        }
        if !self.active {
            return true;
        }
        // the VM's hook expects the callee's closure in the root frame now
        if !rn_core::jit_hooks::rec_retail(st, st.ci(), callee.as_ptr() as usize) {
            self.abort(Ab::Nyi);
            return true;
        }
        self.ir.emit_nofold(TAILF, T_INT, tref_ref(fr), kp);
        for s in 1..1 + f.maxstack.max(ms) {
            *ixm!(self.slot[..], s) = 0;
        }
        for j in 0..nargs.max(np) {
            let v = if j < nargs {
                args[j as usize]
            } else {
                tref(REF_NIL, T_NIL)
            };
            *ixm!(self.slot[..], 1 + j) = v;
            self.written.set(1 + j);
        }
        self.frames[0] = Frame3 {
            base: 1,
            proto: &*cp as *const Proto as usize,
            cl: fr,
            call_pc: 0,
            ret_a: 0,
            maxstack: ms,
            low: clow,
            si: csi,
            nres: f.nres,
            tail: true,
        };
        self.head_pc = u32::MAX;
        self.back_at = u32::MAX;
        self.vdepth = 0;
        self.nretf += 1;
        self.extent = self.extent.max(1 + ms);
        true
    }

    /// 142C: library functions with a recorded helper (the old recorder's LIB kinds, `lj_ffrecord.c`): `string.sub(s, i [, j])` (a short
    /// result), `string.byte(s [, i])` (one position inside the string), `table.insert(t, v)` (no metatable, a value that is not nil or a
    /// float: `t[#t + 1] = v` by the `TSET` helper and the table barrier). The callee's identity is guarded; a helper that returns 0 did
    /// nothing and the trace exits before the call. False: not one of these forms (the caller goes on with the other fast paths).
    fn libcall(
        &mut self,
        st: &mut State,
        a: u32,
        addr: usize,
        nargs: u32,
        want: i32,
        tail: bool,
    ) -> bool {
        use rn_core::jit_hooks::libfn as L;
        let Some(f) = rn_core::jit_hooks::libfn_of(addr).filter(|_| !off(4)) else {
            return false;
        };
        let ok = match f {
            L::STR_SUB => (2..=3).contains(&nargs),
            L::STR_BYTE => (1..=2).contains(&nargs),
            L::TBL_INSERT => nargs == 2,
            _ => false,
        };
        if !ok {
            return false;
        }
        let base = self.frames[self.depth].base;
        let fr = self.rd(st, a);
        let kf = tref_ref(self.ir.kptr(addr as u64));
        self.guard(EQ, T_CFN, tref_ref(fr), kf);
        let x = self.rd(st, a + 1);
        let vx = self.val(st, base + a + 1);
        if !self.active {
            return true;
        }
        let int_arg = |me: &mut Self, st: &mut State, k: u32, dflt: i32| -> Option<(TRef, i64)> {
            if k > nargs {
                return Some((me.ir.kint(dflt), i64::from(dflt)));
            }
            let t = me.rd(st, a + k);
            let v = me.val(st, base + a + k).as_int()?;
            (tref_t(t) == T_INT).then_some((t, v))
        };
        let mut res = [0 as TRef; 1];
        let mut n = 0;
        match f {
            L::STR_SUB | L::STR_BYTE => {
                let (Some(s), T_STR) = (vx.as_strref(), tref_t(x)) else {
                    self.abort(Ab::Nyi);
                    return true;
                };
                let l = s.get().as_bytes().len() as i64;
                let Some((i, vi)) = int_arg(self, st, 2, 1) else {
                    self.abort(Ab::Nyi);
                    return true;
                };
                let rel = |p: i64| if p >= 0 { p } else { l + p + 1 };
                if f == L::STR_BYTE {
                    let p = rel(vi);
                    if p < 1 || p > l {
                        self.abort(Ab::Nyi);
                        return true;
                    }
                    let args = tref_ref(self.ir.emit(CARG, T_NIL, tref_ref(x), tref_ref(i)));
                    let b1 = self.guard(CALLN, T_INT, args, u32::from(call::CI_STRBYTE));
                    let k1 = tref_ref(self.ir.kint(1));
                    res[0] = self.ir.emit(SUB, T_INT, tref_ref(b1), k1);
                } else {
                    let Some((j, vj)) = int_arg(self, st, 3, -1) else {
                        self.abort(Ab::Nyi);
                        return true;
                    };
                    // the piece seen must be a short string (the helper refuses a long one; the trace would always exit)
                    let st0 = rel(vi).max(1);
                    let en = rel(vj).min(l);
                    if en - st0 + 1 > rn_core::string::MAX_SHORT_LEN as i64 {
                        self.abort(Ab::Nyi);
                        return true;
                    }
                    let c1 = tref_ref(self.ir.emit(CARG, T_NIL, tref_ref(x), tref_ref(i)));
                    let args = tref_ref(self.ir.emit(CARG, T_NIL, c1, tref_ref(j)));
                    res[0] = self.guard(CALLN, T_STR, args, u32::from(call::CI_STRSUB));
                }
                n = 1;
            }
            _ => {
                // `table.insert(t, v)`
                let (Some(tbl), T_TAB) = (vx.as_table(), tref_t(x)) else {
                    self.abort(Ab::Nyi);
                    return true;
                };
                let v = self.rd(st, a + 2);
                let vt = tref_t(v);
                if tbl.metatable().is_some()
                    || vt == T_NIL
                    || vt == T_NUM
                    || vt == T_MASK
                    || !self.active
                {
                    self.abort(Ab::Nyi);
                    return true;
                }
                // (no metatable: neither `__len` nor `__newindex`)
                self.newindex_guard(st, x, tbl);
                let len = self.calln(call::CI_TLEN, T_INT, x, None);
                let k1 = tref_ref(self.ir.kint(1));
                // (MUTANT `v3_tinsert_key_off`: the store goes to `#t`, over the last element)
                let key = if crate::tr::mutants::active("v3_tinsert_key_off") {
                    len
                } else {
                    self.ir.emit(ADD, T_INT, tref_ref(len), k1)
                };
                let payload = if vt <= T_TRUE { self.ir.kint(0) } else { v };
                let tag = self.ir.kint(i32::from(crate::tr3::asm::tag_of(vt)));
                let c1 = tref_ref(self.ir.emit(CARG, T_NIL, tref_ref(x), tref_ref(key)));
                let c2 = tref_ref(self.ir.emit(CARG, T_NIL, c1, tref_ref(payload)));
                let args = tref_ref(self.ir.emit(CARG, T_NIL, c2, tref_ref(tag)));
                self.guard(CALLN, T_INT, args, u32::from(call::CI_TSET));
                self.tbar(x, v);
            }
        }
        if !self.active {
            return true;
        }
        if tail {
            self.pop_frame(&res[..n]);
        } else {
            self.place(a, &res[..n], want);
        }
        true
    }

    /// 142C: an inner integer `FORPREP` in the root frame of a side trace (LuaJIT `rec_loop_interp` / `TRLINK_ROOT`): the loop's preparation
    /// (5.5 layout: `count, step, control` from `init, limit, step`; the outcome of the entry test guarded), then the trace links to the
    /// inner loop's trace at the body's head (the next step), or stops there when the inner loop has none. An empty loop goes on behind it.
    pub(super) fn rec_forprep(&mut self, st: &mut State, idx: usize, i: Instruction) {
        let a = i.a();
        let base = self.frames[0].base;
        let (vi, vl, vs) = (
            self.val(st, base + a).as_int(),
            self.val(st, base + a + 1).as_int(),
            self.val(st, base + a + 2).as_int(),
        );
        let (Some(vi), Some(vl), Some(vs)) = (vi, vl, vs) else {
            self.abort(Ab::Nyi);
            return;
        };
        let ok_tags = [a, a + 1, a + 2]
            .iter()
            .all(|&r| self.val(st, base + r).tag() == LUA_VNUMINT);
        let Ok(step) = i32::try_from(vs) else {
            self.abort(Ab::Nyi);
            return;
        };
        if self.depth != 0
            || self.kind != KIND_SIDE
            || self.no_link
            || step == 0
            || !ok_tags
            || off(16)
        {
            self.abort(Ab::Nyi);
            return;
        }
        let init = self.rd(st, a);
        let limit = self.rd(st, a + 1);
        let stp = self.rd(st, a + 2);
        if !self.active {
            return;
        }
        let ks = tref_ref(self.ir.kint(step));
        if tref_ref(stp) != ks {
            self.guard(EQ, T_INT, tref_ref(stp), ks);
        }
        let skip = if step > 0 { vi > vl } else { vi < vl };
        // the entry test as seen
        let (o, x, y) = match (step > 0, skip) {
            (true, true) => (GT, init, limit),
            (true, false) => (LE, init, limit),
            (false, true) => (LT, init, limit),
            (false, false) => (GE, init, limit),
        };
        self.guard(o, T_INT, tref_ref(x), tref_ref(y));
        if skip {
            return;
        }
        // the iteration count: `(limit - init) / step` (`(init - limit) / -step` for a negative step), non-negative here
        let (hi, lo) = if step > 0 {
            (limit, init)
        } else {
            (init, limit)
        };
        let diff = self.ir.emit(SUB, T_INT, tref_ref(hi), tref_ref(lo));
        let k0 = tref_ref(self.ir.kint(0));
        // (a range beyond 2^63 wraps negative: exit)
        self.guard(GE, T_INT, tref_ref(diff), k0);
        let m = step.unsigned_abs();
        let count = if m == 1 {
            diff
        } else {
            let km = self.ir.kint(m as i32);
            self.calln(call::CI_IIDIV, T_INT, diff, Some(km))
        };
        self.wr(a, count);
        self.wr(a + 1, stp);
        self.wr(a + 2, init);
        // the next step is the inner loop's head: the link (or the stop) happens there
        self.back_at = idx as u32 + 1;
    }

    /// The `__newindex` exclusion of a store into `t` (LuaJIT `lj_record_idx`'s metamethod check for a store): no metatable, or one whose
    /// cached absence bit of `__newindex` is set (the bit is cleared when a key is added to it).
    fn newindex_guard(&mut self, st: &mut State, t: TRef, tbl: TableRef) {
        // (MUTANT `v3_newindex_unguarded`: no metatable check: a store skips a `__newindex` added later)
        if crate::tr::mutants::active("v3_newindex_unguarded") {
            return;
        }
        let mtr = tref_ref(self.ir.emit(FLOAD, T_TAB, tref_ref(t), FL_TAB_META));
        match tbl.metatable() {
            None => {
                let knul = tref_ref(self.ir.knull(T_TAB));
                self.guard(EQ, T_TAB, mtr, knul);
            }
            Some(mt) => {
                if st.g().heap.fast_tm(Some(mt), Tm::NewIndex).is_some() {
                    self.abort(Ab::Nyi);
                    return;
                }
                let kmt = tref_ref(self.ir.kgc(mt.as_ptr() as u64, T_TAB));
                self.guard(EQ, T_TAB, mtr, kmt);
                let fl = tref_ref(self.ir.emit(FLOAD, T_U32, kmt, FL_TAB_FLAGS));
                let bit = tref_ref(self.ir.kint(1 << Tm::NewIndex as u8));
                let x = tref_ref(self.ir.emit(BAND, T_INT, fl, bit));
                let z = tref_ref(self.ir.kint(0));
                self.guard(NE, T_INT, x, z);
            }
        }
    }

    /// The table barrier of a store of `v` into `t`: none for a value that is not collectable or a table this trace allocated.
    fn tbar(&mut self, t: TRef, v: TRef) {
        let tv = tref_t(v);
        if matches!(tv, T_NIL | T_FALSE | T_TRUE | T_INT | T_NUM | T_LUD | T_CFN)
            || (!is_k(tref_ref(t)) && self.ir.at(tref_ref(t)).o == TNEW)
        {
            return;
        }
        self.ir.emit(TBAR, T_TAB, tref_ref(t), tref_ref(v));
    }

    /// `t[key] = v` for a short-string constant key.
    pub(super) fn field_set(
        &mut self,
        st: &mut State,
        tbl: TableRef,
        t: TRef,
        key: StrRef,
        kptr: u64,
        v: TRef,
    ) {
        if !(!is_k(tref_ref(t)) && self.ir.at(tref_ref(t)).o == TNEW) {
            self.newindex_guard(st, t, tbl);
        }
        if !self.active {
            return;
        }
        let kref = self.ir.kgc(kptr, T_STR);
        let hr = match tbl.short_str_node(key) {
            Some(idx) if idx < 1 << 15 => {
                let node = self.hdr(t, tbl);
                let ks = tref_ref(self.ir.kslot(kref, idx as u32));
                self.guard(HREFK, T_P64, node, ks)
            }
            Some(_) => {
                self.abort(Ab::Nyi);
                return;
            }
            // absent: the insertion (the helper does nothing when the key is there after all; the trace exits)
            None => self.guard(NEWREF, T_P64, tref_ref(t), tref_ref(kref)),
        };
        if !self.active {
            return;
        }
        self.ir.emit(HSTORE, tref_t(v), tref_ref(hr), tref_ref(v));
        self.tbar(t, v);
    }

    /// `t[key] = v` for an integer key in the array part (5.5 layout).
    pub(super) fn array_set(
        &mut self,
        st: &mut State,
        tbl: TableRef,
        t: TRef,
        key: i64,
        k: TRef,
        v: TRef,
    ) {
        if cfg!(rustynail_lua54) || tbl.peek_int_arr(key).is_none() {
            self.abort(Ab::Nyi);
            return;
        }
        if !(!is_k(tref_ref(t)) && self.ir.at(tref_ref(t)).o == TNEW) {
            self.newindex_guard(st, t, tbl);
        }
        let tr = tref_ref(t);
        // (143I: 143F's slot reference and store form: `ASREF` with the negated index, the float-array bit cleared by a store of a value
        // that is neither a float nor nil (a nil stores a NaN payload), a snapshot of its own behind the store)
        let ar = self.array_ref(t, k);
        let vt = tref_t(v);
        // (MUTANT `v3_fclr_skip`: a store of a non-float does not clear the float-array bit)
        if rn_core::table::BITFARR != 0
            && rn_core::table::farr_on()
            && !matches!(vt, T_NUM | T_NIL)
            && !crate::tr::mutants::active("v3_fclr_skip")
        {
            self.ir.emit(FCLR, T_NIL | T_MARK, tr, 0);
        }
        let sr = tref_ref(self.ir.emit(ASREF, T_P64, ar, 0));
        self.ir.emit(ASTORE, vt | T_MARK, sr, tref_ref(v));
        self.tbar(t, v);
        // (MUTANT `v3_needsnap_skip`: no snapshot of its own after an array load / store)
        self.needsnap = !crate::tr::mutants::active("v3_needsnap_skip");
        prim_stat(|s| s.astores += 1);
    }

    /// `SETLIST A B C k` of a table this trace allocated with the room (`NEWTABLE`'s array size): the stores into its array part.
    pub(super) fn setlist(&mut self, st: &mut State, i: Instruction, code: &[u32], idx: usize) {
        let a = i.a();
        #[cfg(not(rustynail_lua54))]
        let (b, mut c, cmul) = (i.vb(), i.vc(), rn_core::instruction::MAXARG_VC + 1);
        #[cfg(rustynail_lua54)]
        let (b, mut c, cmul) = (i.b(), i.c(), rn_core::instruction::MAXARG_C + 1);
        if i.k() != 0 {
            let Some(&w) = code.get(idx + 1) else {
                self.abort(Ab::Nyi);
                return;
            };
            c = c.wrapping_add(Instruction(w).ax().wrapping_mul(cmul));
        }
        let n = if b == 0 {
            match self.to_top(a + 1) {
                Some(n) => n,
                None => {
                    self.abort(Ab::Nyi);
                    return;
                }
            }
        } else {
            b
        };
        let t = self.rd(st, a);
        let tv = self.val(st, self.frames[self.depth].base + a);
        let tr = tref_ref(t);
        if tv.as_table().is_none() {
            self.abort(Ab::Nyi);
            return;
        }
        if cfg!(rustynail_lua54)
            || is_k(tr)
            || self.ir.at(tr).o != TNEW
            || self.ir.kint_val(u32::from(self.ir.at(tr).op2)) < (c + n) as i32
        {
            self.abort(Ab::Nyi);
            return;
        }
        let arr = tref_ref(self.ir.emit(FLOAD, T_P64, tr, FL_TAB_ARRAY));
        for j in 0..n {
            let v = self.rd(st, a + 1 + j);
            let k = tref_ref(self.ir.kint((c + j) as i32));
            let ar = tref_ref(self.ir.emit(AREF, T_P64, arr, k));
            // (143I: 143F's store form; a table this trace allocated is no float array: no clear)
            let sr = tref_ref(self.ir.emit(ASREF, T_P64, ar, 0));
            self.ir.emit(ASTORE, tref_t(v), sr, tref_ref(v));
        }
    }

    /// `SETUPVAL A B`: the upvalue's value (`UREF`, the range guard, `USTORE`) and its barrier.
    pub(super) fn upval_set(
        &mut self,
        st: &mut State,
        cl: &rn_core::value::Gc<rn_core::func::LClosure>,
        a: u32,
        n: usize,
    ) {
        let uv = cl.upval(n);
        let at = uv.value_ptr() as usize;
        let lo = st.slot_ptr(StkId(self.root_abs)) as usize;
        if uv.is_open() && at >= lo && at < lo + (MAX_SLOTS * VALUE_SIZE as usize) {
            self.abort(Ab::Nyi);
            return;
        }
        let v = self.rd(st, a);
        if !self.active
            || (tref_t(v) == T_STR
                && self
                    .val(st, self.frames[self.depth].base + a)
                    .is_long_string())
        {
            self.abort(Ab::Nyi);
            return;
        }
        let c = tref_ref(self.closure_ref());
        let u = tref_ref(self.ir.emit(UREF, T_P64, c, n as u32));
        let lim = tref_ref(
            self.ir
                .kint(((self.frames[0].maxstack) * VALUE_SIZE) as i32),
        );
        self.guard(UVGE, T_INT, u, lim);
        self.ir.emit(USTORE, tref_t(v), u, tref_ref(v));
        if !matches!(
            tref_t(v),
            T_NIL | T_FALSE | T_TRUE | T_INT | T_NUM | T_LUD | T_CFN
        ) {
            self.ir.emit(TBAR, T_P64, u, tref_ref(v));
        }
    }

    /// `MOD` / `IDIV` / `POW` on numbers: integers through the helpers (the divisor guarded non-zero), floats through theirs.
    pub(super) fn arith2(&mut self, o: u8, x: TRef, y: TRef) -> TRef {
        let (tx, ty) = (tref_t(x), tref_t(y));
        if (tx != T_INT && tx != T_NUM) || (ty != T_INT && ty != T_NUM) {
            self.abort(Ab::Type);
            return x;
        }
        if tx == T_INT && ty == T_INT && o != 2 {
            let yr = tref_ref(y);
            if is_k(yr) {
                if self.ir.kint_val(yr) == 0 {
                    self.abort(Ab::Nyi);
                    return x;
                }
            } else {
                let z = tref_ref(self.ir.kint(0));
                self.guard(NE, T_INT, yr, z);
            }
            return self.calln(
                if o == 0 {
                    call::CI_IMOD
                } else {
                    call::CI_IIDIV
                },
                T_INT,
                x,
                Some(y),
            );
        }
        let a = self.num(x);
        let b = self.num(y);
        let cid = match o {
            0 => call::CI_FMOD,
            1 => call::CI_FIDIV,
            _ => call::CI_POW,
        };
        self.calln(cid, T_NUM, a, Some(b))
    }

    /// The integer bit operations (`BAND BOR BXOR`) on two integers.
    pub(super) fn bitop(&mut self, o: u8, x: TRef, y: TRef) -> TRef {
        if tref_t(x) != T_INT || tref_t(y) != T_INT {
            self.abort(Ab::Nyi);
            return x;
        }
        self.ir.emit(o, T_INT, tref_ref(x), tref_ref(y))
    }

    /// `#v`: a short string's length byte, the border of a table without a metatable (`luaH_getn`, its metatable guarded absent).
    pub(super) fn len(&mut self, st: &mut State, v: TRef, vv: &Value) -> TRef {
        match tref_t(v) {
            T_STR if !vv.is_long_string() => self.ir.emit(FLOAD, T_INT, tref_ref(v), FL_STR_SHRLEN),
            T_TAB if vv.as_table().is_some_and(|t| t.metatable().is_none()) => {
                let mtr = tref_ref(self.ir.emit(FLOAD, T_TAB, tref_ref(v), FL_TAB_META));
                let knul = tref_ref(self.ir.knull(T_TAB));
                self.guard(EQ, T_TAB, mtr, knul);
                let _ = st;
                self.calln(call::CI_TLEN, T_INT, v, None)
            }
            _ => {
                self.abort(Ab::Nyi);
                v
            }
        }
    }
}
