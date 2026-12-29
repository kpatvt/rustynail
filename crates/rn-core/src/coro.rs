//! Coroutines: `lua_resume`, `lua_yieldk`, the unrolling of an interrupted coroutine
//! (`unroll`, `finishCcall`, `finishpcallk`, `precover`) and `lua_closethread` (port of the
//! second half of `ldo.c`).
//!
//! A yield is `Err(Status::Yield)` travelling up the Rust frames to [`State::resume`]; the
//! `CallInfo` chain of the coroutine is left untouched, so [`State::resume`] can later finish
//! every interrupted native frame (through its continuation) and Lua frame (`finish_op`).
use crate::instruction::Instruction;
use crate::state::*;
use crate::status::{LuaResult, Status};
use crate::value::*;
use crate::ver::active::OpCode;

/// BUNDLE-T: the fused resume path ([`State::resume_fused`]). Off with the cargo feature `coro_nofuse` (A/B builds).
pub const CORO_FUSED: bool = !cfg!(feature = "coro_nofuse");

/// N2 step 1: the direct `coroutine.yield` (`State::yield_direct`, taken by the library function through [`State::yield_nfast`]). Off with the cargo feature `coro_noyield` (A/B builds).
pub const CORO_YIELD_DIRECT: bool = !cfg!(feature = "coro_noyield");

/// N2 step 2: the fused resume runs its protected part inline and skips `resume_finish` for a status that is not an error
/// ([`State::resume_fused`]). Off with the cargo feature `coro_noresume` (A/B builds).
pub const CORO_RESUME_INL: bool = !cfg!(feature = "coro_noresume");

/// N2b step 1: the direct `coroutine.wrap` function / `coroutine.resume` ([`State::coro_resume_direct`], taken by the library functions when
/// their frame was pushed by the native call path, [`CIST_NFAST`]). Off with the cargo feature `coro_nodirect` (A/B builds).
pub const CORO_DIRECT: bool = !cfg!(feature = "coro_nodirect");

/// N2b step 2: the fused resume runs the interpreter (`vm_unsafe::run`) directly instead of through `g.executor` / `vm::execute`. Off with
/// the cargo feature `coro_norun` (A/B builds).
pub const CORO_RUN_DIRECT: bool = !cfg!(feature = "coro_norun");

/// N2b step 3: the fused resume also starts a coroutine (status `Ok`, only the base frame, a body to call). Off with the cargo feature
/// `coro_nostart` (A/B builds).
pub const CORO_START: bool = !cfg!(feature = "coro_nostart");

/// The rest of the library's `auxwrap` / `co_resume` after a fused attempt that did not end in `ResumeOut::Ok` (errors of the coroutine
/// and of the resume itself, the slow resume): `(st, co, narg, out, is_resume)` -> the library function's result (its results on top
/// of `st`) or its error.
pub type CoroRestFn = fn(&mut State, State, usize, ResumeOut, bool) -> LuaResult<usize>;

/// The library functions of the direct path (registered by `rn_std::lib_coroutine::open`; 0 before): `auxwrap` (the C function of every
/// `coroutine.wrap` closure, for the tier-1 helper `jit_cowrap`, section 105.4) and the [`CoroRestFn`]. Process-wide statics: every state of
/// the process registers the same functions.
static WRAP_FN: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static REST_FN: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Register the library's `auxwrap` and the rest of `auxwrap` / `coroutine.resume` for [`State::coro_resume_direct`].
pub fn register_resume_fns(wrap: NativeFn, rest: CoroRestFn) {
    use std::sync::atomic::Ordering::Relaxed;
    REST_FN.store(rest as usize, Relaxed);
    WRAP_FN.store(wrap as usize, Relaxed);
}

/// Section 118 (`coent`, set by the JIT from its trace limits): bit mask of the compiled-coroutine-body paths.
static COENT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Section 118: set the `coent` bits (the JIT, from `TrLimits::coent`).
pub fn set_coent(v: u32) {
    COENT.store(v, std::sync::atomic::Ordering::Relaxed);
}

/// Section 156J (`coswitch`, set by the JIT from its trace limits): the direct switch takes [`State::wrap_switch_hot`] for the common case.
static COSWITCH: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Section 156J: set the `coswitch` knob (the JIT, from `TrLimits::coswitch`).
pub fn set_coswitch(v: u32) {
    COSWITCH.store(v, std::sync::atomic::Ordering::Relaxed);
}

/// Section 118: the `coent` bits.
#[inline(always)]
pub fn coent() -> u32 {
    COENT.load(std::sync::atomic::Ordering::Relaxed)
}

/// Section 118: instructions [`resume_in_loop`] looks ahead.
const LOOP_SCAN: usize = 48;

/// Section 118: does the code from `pc` (an index into `code`) reach, within [`LOOP_SCAN`] instructions, a backward jump (`JMP`, `FORLOOP`,
/// `TFORLOOP`) to an instruction before `pc`? Then a coroutine resumed at `pc` runs on to a back-edge (its yield is inside a loop) and the
/// entry into compiled code pays; one resumed behind its last loop (a body that returns after the yield) stays in the interpreter.
#[inline]
pub(crate) fn resume_in_loop(code: &[u32], pc: usize) -> bool {
    let end = code.len().min(pc + LOOP_SCAN);
    for j in pc..end {
        let i = Instruction(code[j]);
        let t = match i.opcode() {
            Some(OpCode::Jmp) if i.sj() < 0 => j as i64 + 1 + i64::from(i.sj()),
            Some(OpCode::Forloop | OpCode::Tforloop) => j as i64 + 1 - i64::from(i.bx()),
            _ => continue,
        };
        if t < pc as i64 {
            return true;
        }
    }
    false
}

/// Is `f` the registered `auxwrap` (the tier-1 helper `jit_cowrap` only: the native call path tests nothing, section 109)?
#[inline(always)]
pub(crate) fn is_wrap_fn(f: NativeFn) -> bool {
    CORO_DIRECT && f as usize == WRAP_FN.load(std::sync::atomic::Ordering::Relaxed)
}

/// Test-only mutants of the fused resume (feature `jit_trace_mut`, set by `rn_jit::tr::mutants::apply_vm_mutants`): a bit mask,
/// `1` `cofuse_room_skip`, `2` `cofuse_hook_ignored`, `4` `cofuse_ncalls_skip`, `8` `cofuse_finish_op_skip`, `16` `cofuse_wanted_nil_skip`,
/// `32` `cofuse_results_room_skip`, `64` `cofuse_prev_c_ignored`, `128` `coyield_yieldable_skip`, `256` `coyield_nargs_wrong`,
/// `512` `coyield_status_skip`, `1024` `coinl_err_as_ok`, `2048` `codirect_hook_ignored`, `4096` `codirect_true_skip`, `8192`
/// `codirect_nil_pad_skip`, `16384` `codirect_rest_flag`, `32768` `costart_func_off`; section 118: `65536` `coyield_t1_nvals_off`,
/// `131072` `cowsw_true_skip`, `262144` `cowsw_nil_pad_skip`, `524288` `cowsw_ncalls_skip`; section 156J: `1 << 22` `coswitch_hook_ignored`,
/// `1 << 23` `coswitch_ccalls_skip`, `1 << 24` `coswitch_rehook_skip`.
#[cfg(feature = "jit_trace_mut")]
static MUT_COFUSE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Select the fused-resume mutants (feature `jit_trace_mut`); see [`MUT_COFUSE`] for the bits.
#[cfg(feature = "jit_trace_mut")]
pub fn set_mut_cofuse(mask: u32) {
    MUT_COFUSE.store(mask, std::sync::atomic::Ordering::Relaxed);
}

#[inline(always)]
pub(crate) fn mut_cofuse(bit: u32) -> bool {
    #[cfg(feature = "jit_trace_mut")]
    return MUT_COFUSE.load(std::sync::atomic::Ordering::Relaxed) & bit != 0;
    #[cfg(not(feature = "jit_trace_mut"))]
    {
        let _ = bit;
        false
    }
}

/// True if any coroutine-fusion mutant bit is active (always false without `jit_trace_mut`).
#[inline(always)]
pub fn mut_cofuse_any() -> bool {
    #[cfg(feature = "jit_trace_mut")]
    return MUT_COFUSE.load(std::sync::atomic::Ordering::Relaxed) != 0;
    #[cfg(not(feature = "jit_trace_mut"))]
    false
}

/// Result of [`State::resume_fused`].
pub enum ResumeOut {
    /// Not applicable; nothing was modified.
    Slow,
    /// Resumed; `n` results (or yielded values) were moved to the resumer's stack.
    Ok(usize),
    /// Resumed, but the resumer has no room for the results.
    TooMany,
    /// The coroutine raised an error; the error object was moved to the resumer's stack.
    Err,
}

fn is_error(s: Status) -> bool {
    !matches!(s, Status::Ok | Status::Yield)
}

impl State {
    /// Section 105.4 (`jit_cowrap`, through `native_fast_impl::<true>`): `f` is the registered `auxwrap`, its C frame is pushed by the
    /// native call path: [`State::coro_resume_direct`] for the closure's coroutine (`auxwrap` itself raises the error of a closure without
    /// one).
    #[inline(always)]
    pub(crate) fn coro_direct(&mut self, f: NativeFn) -> LuaResult<usize> {
        let func = self.ci().r().func;
        match self
            .get(func)
            .as_cclosure()
            .and_then(|cl| cl.upvalue(0).as_thread())
        {
            Some(th) => self.coro_resume_direct(th, false),
            None => f(self),
        }
    }

    /// Section 109: may a coroutine library function take its direct path (its C frame was pushed by the native call path,
    /// [`CIST_NFAST`], and the knob is on)?
    #[inline(always)]
    pub fn coro_nfast(&self) -> bool {
        CORO_DIRECT && self.ci().r().callstatus & CIST_NFAST != 0
    }

    /// N2b step 1: `auxwrap` (`!is_resume`) or `coroutine.resume` (`is_resume`) of the coroutine `th`, called from the library function
    /// whose C frame the native call path pushed ([`State::coro_nfast`]: no hook was set at the call, the generic result move of that path
    /// follows). Does what the library function does, with the fused resume inline: the results are left on top and their number
    /// returned; or, for a fixed wanted-result count of at most 3 and no hook, the results are moved to the function slot and `top` set
    /// after them and their number (the wanted count) returned, so that the result move of the native call path copies each value onto
    /// itself (what `post_call` would do, without the second copy).
    #[inline(always)]
    pub fn coro_resume_direct(&mut self, th: Gc<Thread>, is_resume: bool) -> LuaResult<usize> {
        let ci = self.ci();
        let func = ci.r().func;
        let mut co = State::from_thread(th);
        let narg = self.top() - (func + 1 + usize::from(is_resume));
        let out = match co.resume_fused_run(self, narg) {
            None => ResumeOut::Slow,
            Some((status, nres)) => {
                let fw = ci.r().callstatus & (CIST_TBC | CIST_NRESULTS);
                if (status == Status::Ok || status == Status::Yield)
                    && fw != 0
                    && fw <= 4
                    && (self.hook_mask() == 0 || mut_cofuse(2048))
                    && (self.stack_size() as isize) - (self.top().0 as isize) > (nres + 1) as isize
                {
                    // `post_call` of the C frame (`moveresults` for `fw - 1` wanted values) straight from the coroutine's stack; the room
                    // check above is the one `auxresume` makes (`lua_checkstack(L, nres + 1)` cannot fail when no growth is needed)
                    let wanted = fw as usize - 1;
                    let ctop = co.top();
                    let first = ctop - nres;
                    // SAFETY: `nres` values below `co`'s top; `wanted <= 3` slots from `func` are inside the resumer's frame (the C
                    // frame's `func` + `LUA_MINSTACK`).
                    unsafe {
                        let src = co.slot_ptr(first);
                        let dst = self.slot_ptr(func);
                        let val = |j: usize| {
                            if j < nres {
                                Value::load(src.add(j))
                            } else {
                                Value::NIL
                            }
                        };
                        // (mutant `codirect_nil_pad_skip`: the wanted values beyond the results are not set to nil)
                        let pad = !mut_cofuse(8192);
                        let put = |k: usize, j: usize| {
                            if j < nres || pad {
                                Value::store(dst.add(k), val(j));
                            }
                        };
                        // (mutant `codirect_true_skip`: the `true` of `coroutine.resume` is left out)
                        if is_resume && !mut_cofuse(4096) {
                            if wanted > 0 {
                                Value::store(dst, Value::TRUE);
                            }
                            if wanted > 1 {
                                put(1, 0);
                            }
                            if wanted > 2 {
                                put(2, 1);
                            }
                        } else {
                            if wanted > 0 {
                                put(0, 0);
                            }
                            if wanted > 1 {
                                put(1, 1);
                            }
                            if wanted > 2 {
                                put(2, 2);
                            }
                        }
                    }
                    co.set_top(first);
                    self.set_top(func + wanted);
                    return Ok(wanted);
                }
                co.resume_fused_results(self, status, nres)
            }
        };
        if let ResumeOut::Ok(n) = out {
            if !is_resume {
                return Ok(n);
            }
            // `true` + the `n` values: shift them up one slot (room for `n + 1` was checked by the fused resume)
            let t = self.top();
            let first = t - n;
            // SAFETY: `n` values below `top` plus the free slot at `top` (checked by `resume_fused_results`).
            unsafe {
                let p = self.slot_ptr(first);
                for i in (0..n).rev() {
                    Value::store(p.add(i + 1), Value::load(p.add(i)));
                }
                Value::store(p, Value::TRUE);
            }
            self.set_top(t + 1);
            return Ok(n + 1);
        }
        // SAFETY: registered by the library that calls this function (so it is set).
        let rest: CoroRestFn = unsafe {
            std::mem::transmute::<usize, CoroRestFn>(
                REST_FN.load(std::sync::atomic::Ordering::Relaxed),
            )
        };
        rest(self, co, narg, out, is_resume != mut_cofuse(16384)) // (mutant `codirect_rest_flag`: the other library function's rest)
    }

    /// N2 step 1: `coroutine.yield` (the library function `co_yield`): when its C frame was pushed by the native call path
    /// ([`CIST_NFAST`]: no hook is set, the arguments are the values above `ci.func`, section 109) and the thread is yieldable, the
    /// yield of `State::yield_direct`; otherwise `yield_k(nargs, 0, None)`, which raises the reference's errors.
    #[inline(always)]
    pub fn yield_nfast(&mut self) -> LuaResult<usize> {
        let ci = self.ci();
        if CORO_YIELD_DIRECT && ci.r().callstatus & CIST_NFAST != 0 {
            if let Some(s) = self.yield_direct(ci) {
                return Err(s);
            }
        }
        let n = self.nargs();
        self.yield_k(n, 0, None)
    }

    /// N2 step 1: `coroutine.yield` from a C frame pushed by the native call path (`native_fast_impl`: no hook is
    /// set, the arguments are the values above `ci.func`). Does what `co_yield` + `yield_k(nargs, 0, None)` do for a native frame
    /// without a continuation: `Err(Status::Yield)` with `status = Yield` and the number of yielded values
    /// in `ci.u2`. `None`: not yieldable (main thread or inside a non-yieldable call): the caller runs `yield_k`, which
    /// raises the reference's error.
    #[inline(always)]
    pub(crate) fn yield_direct(&mut self, ci: Ci) -> Option<Status> {
        if !self.yieldable() && !mut_cofuse(128) {
            return None;
        }
        let mut n = (self.top() - (ci.r().func + 1)) as i32;
        if mut_cofuse(256) {
            n += 1;
        }
        if !mut_cofuse(512) {
            self.tm().status = Status::Yield;
        }
        ci.w().u2 = n; // save number of results
        Some(Status::Yield)
    }

    /// `lua_yieldk`: yield `nresults` values from the top of the stack. A native function must
    /// `return st.yield_k(..)`. From a hook (`Ok(0)`) the caller (`hook`) notices the status.
    pub fn yield_k(&mut self, nresults: usize, ctx: isize, k: Option<KFn>) -> LuaResult<usize> {
        let ci = self.ci();
        if !self.yieldable() {
            return Err(if self.is_main_thread() {
                self.run_error(b"attempt to yield from outside a coroutine")
            } else {
                self.run_error(b"attempt to yield across a C-call boundary")
            });
        }
        self.tm().status = Status::Yield;
        ci.w().u2 = nresults as i32; // save number of results
        if ci.r().is_lua() {
            // inside a hook
            debug_assert!(nresults == 0 && k.is_none());
            return Ok(0);
        }
        ci.w().k = k;
        if k.is_some() {
            ci.w().ctx = ctx;
        }
        Err(Status::Yield)
    }

    /// `finishpcallk`: finish the job of `pcall_k` after it was interrupted by a yield.
    fn finish_pcallk(&mut self, ci: Ci) -> LuaResult<Status> {
        let mut status = Self::status_from_code(ci.r().recst());
        if status == Status::Ok {
            status = Status::Yield; // was interrupted by a yield
        } else {
            // error
            let func = StkId(ci.r().u2 as usize);
            self.set_allow_hook(ci.r().callstatus & CIST_OAH != 0);
            let func = self.close(func, status as u8, true)?; // can yield or raise an error
            self.set_error_obj(status, func);
            self.shrink_stack(); // restore stack size in case of overflow
            ci.w().set_recst(0); // clear original status
        }
        ci.w().callstatus &= !CIST_YPCALL;
        let oe = ci.r().old_errfunc as usize;
        self.set_errfunc(oe);
        // if it is here, there were errors or yields; unlike `pcall_k`, do not change status
        Ok(status)
    }

    /// `finishCcall`: complete the execution of a native function interrupted by a yield.
    fn finish_ccall(&mut self, ci: Ci) -> LuaResult<()> {
        let n = if ci.r().callstatus & CIST_CLSRET != 0 {
            // was closing a tbc variable: just redo `post_call`
            ci.r().u2 as usize
        } else {
            let mut status = Status::Yield; // default if there were no errors
            let Some(kf) = ci.r().k else {
                return Err(self.run_error(b"attempt to yield across a C-call boundary"));
            };
            if ci.r().callstatus & CIST_YPCALL != 0 {
                status = self.finish_pcallk(ci)?; // was inside a `pcall_k`: finish it
            }
            self.adjust_results(LUA_MULTRET); // finish `call_k`
            kf(self, status, ci.r().ctx)? // call continuation
        };
        self.post_call(ci, n) // finish `call`
    }

    /// `unroll`: execute the "full continuation" (everything on the frame list) of an interrupted
    /// coroutine until the list is empty (or another interruption leaves through `Err`).
    fn unroll(&mut self) -> LuaResult<()> {
        let base = self.base_ci();
        loop {
            let ci = self.ci();
            if ci.as_ptr() == base.as_ptr() {
                return Ok(());
            }
            if !ci.r().is_lua() {
                self.finish_ccall(ci)?; // complete its execution
            } else {
                crate::vm_unsafe::finish_op(self)?; // finish interrupted instruction
                let ex = self.g().executor;
                ex(self, ci)?; // execute down to higher C boundary
            }
        }
    }

    /// `findpcall`: a suspended protected call (a "recover point") of this thread.
    fn find_pcall(&self) -> Option<Ci> {
        let mut ci = Some(self.ci());
        while let Some(c) = ci {
            if c.r().callstatus & CIST_YPCALL != 0 {
                return Some(c);
            }
            ci = c.previous();
        }
        None
    }

    /// `resume_error`: an error in the call to `resume`, not in the coroutine itself.
    fn resume_error(&mut self, msg: &[u8], narg: usize) -> (Status, usize) {
        let t = self.top() - narg;
        self.set_top(t); // remove args from the stack
        match self.new_str_value(msg) {
            Ok(v) => self.push(v),
            Err(_) => {
                let m = Value::string(self.g().memerrmsg);
                self.push(m);
            }
        }
        (Status::ErrRun, 1)
    }

    /// The protected part of `lua_resume`.
    fn resume_body(&mut self, mut n: usize) -> LuaResult<()> {
        let first_arg = self.top() - n;
        let ci = self.ci();
        if self.status() == Status::Ok {
            // starting a coroutine: just call its body
            self.ccall(first_arg - 1, LUA_MULTRET, 0)
        } else {
            debug_assert!(self.status() == Status::Yield);
            self.tm().status = Status::Ok; // mark that it is running (again)
            if ci.r().is_lua() {
                // yielded inside a hook: the instruction was not executed yet
                // SAFETY: undo the increment made by `trace_exec`.
                ci.w().savedpc = unsafe { ci.r().savedpc.sub(1) };
                self.set_top(first_arg); // discard arguments
                let ex = self.g().executor;
                ex(self, ci)?; // just continue running Lua code
            } else {
                // 'common' yield
                if let Some(k) = ci.r().k {
                    n = k(self, Status::Yield, ci.r().ctx)?; // call continuation
                }
                self.post_call(ci, n)?; // finish `call`
            }
            self.unroll() // run continuation
        }
    }

    /// `precover`: unroll while there are recoverable errors (inside a protected call).
    fn precover(&mut self, mut status: Status) -> Status {
        while is_error(status) {
            let Some(ci) = self.find_pcall() else { break };
            self.set_ci(ci); // go down to the recovery functions
            ci.w().set_recst(status as u8); // status to finish `pcall`
            status = self.raw_run_protected(|s| s.unroll());
        }
        status
    }

    /// `lua_resume`: start or continue the coroutine `self` with `nargs` arguments on its stack
    /// (above the function when starting). Returns the status (`Ok` finished, `Yield`, or an error
    /// with the error object on top) and the number of values to collect from the top of its
    /// stack.
    pub fn resume(&mut self, from: Option<&State>, nargs: usize) -> (Status, usize) {
        if self.status() == Status::Ok {
            // may be starting a coroutine
            let ci = self.ci();
            if ci.as_ptr() != self.base_ci().as_ptr() {
                return self.resume_error(b"cannot resume non-suspended coroutine", nargs);
            } else if self.top() - (ci.r().func + 1) == nargs {
                return self.resume_error(b"cannot resume dead coroutine", nargs);
            }
        } else if self.status() != Status::Yield {
            return self.resume_error(b"cannot resume dead coroutine", nargs);
        }
        let nc = from.map_or(0, |f| get_ccalls(f.ncalls_raw()));
        self.set_ncalls_raw(nc);
        if get_ccalls(self.ncalls_raw()) >= LUAI_MAXCCALLS {
            return self.resume_error(b"C stack overflow", nargs);
        }
        self.tm().ncalls += 1;
        let status = self.raw_run_protected(|s| s.resume_body(nargs));
        self.resume_finish(status)
    }

    /// The part of `lua_resume` after the protected run: recoverable errors, the dead-thread mark, the result count.
    #[inline]
    fn resume_finish(&mut self, mut status: Status) -> (Status, usize) {
        // continue running after recoverable errors
        status = self.precover(status);
        if is_error(status) {
            // unrecoverable error: mark thread as 'dead'
            self.tm().status = status;
            let t = self.top();
            self.set_error_obj(status, t); // push error message
            let t = self.top();
            self.ci().w().top = t;
        } else {
            debug_assert!(status == self.status());
        }
        let ci = self.ci();
        let nres = if status == Status::Yield {
            ci.r().u2 as usize
        } else {
            self.top() - (ci.r().func + 1)
        };
        (status, nres)
    }

    /// BUNDLE-T (`coro_fused`): the whole of `auxresume` (argument move, `lua_resume`, result move) for the common case: `self`
    /// is suspended in a plain `yield` (a native frame without continuation) called by a Lua frame, nobody has a hook, there
    /// is room for the arguments and the C stack limit is not near. Nothing is modified unless the case applies
    /// ([`ResumeOut::Slow`]: use the general `auxresume`). Same results as the general path: `Ok(n)` = `n` values moved to
    /// `from`'s top (success or yield), `Err` = the error object moved to `from`'s top, `TooMany` = not enough room in
    /// `from` for the results (they are dropped; the caller pushes the message).
    pub fn resume_fused(&mut self, from: &mut State, nargs: usize) -> ResumeOut {
        self.resume_fused_inl(from, nargs)
    }

    /// The body of [`State::resume_fused`].
    #[inline(always)]
    fn resume_fused_inl(&mut self, from: &mut State, nargs: usize) -> ResumeOut {
        match self.resume_fused_run(from, nargs) {
            None => ResumeOut::Slow,
            Some((status, nres)) => self.resume_fused_results(from, status, nres),
        }
    }

    /// The first part of [`State::resume_fused`] (inlined into it and into the direct path, [`State::coro_direct`]): the checks, the
    /// argument move and the run. `None`: not applicable, nothing was modified; otherwise the status and the number of values on top
    /// of `self` (the results / yielded values, or the error object).
    #[inline(always)]
    fn resume_fused_run(&mut self, from: &mut State, nargs: usize) -> Option<(Status, usize)> {
        if !CORO_FUSED {
            return None;
        }
        let yci = self.ci();
        let nc = get_ccalls(from.ncalls_raw());
        let top = self.top();
        if (self.hook_mask() != 0 && !mut_cofuse(2))
            || nc >= LUAI_MAXCCALLS
            || ((self.stack_size() as isize) - (top.0 as isize) <= nargs as isize && !mut_cofuse(1))
        {
            return None;
        }
        // `prev`: the Lua frame that called the `yield` of frame `yci`; `None`: starting the coroutine (N2b step 3: the base frame,
        // its body is the value below the arguments; with nothing above the base frame's function the coroutine is dead)
        let prev = match self.status() {
            Status::Yield => {
                if yci.r().callstatus & CIST_C == 0 || yci.r().k.is_some() {
                    return None;
                }
                let prev = yci.previous()?;
                if !prev.r().is_lua() && !mut_cofuse(64) {
                    return None;
                }
                Some(prev)
            }
            Status::Ok
                if CORO_START
                    && yci.as_ptr() == self.base_ci().as_ptr()
                    && top.0 > yci.r().func.0 + 1 =>
            {
                None
            }
            _ => return None,
        };
        // ---- committed: `check_stack_api(nargs)` + `xmove(from -> self, nargs)`
        let ftop = from.top();
        let first = ftop - nargs;
        // (mutant `cofuse_room_skip`: no room check, so the values that do not fit are silently dropped)
        let room = (self.stack_size() as isize) - (top.0 as isize) - 1;
        let nargs = if mut_cofuse(1) && (nargs as isize) > room {
            room.max(0) as usize
        } else {
            nargs
        };
        // SAFETY: both ranges are inside the stack blocks (`nargs` values below `from`'s top; room checked above).
        unsafe {
            let src = from.slot_ptr(first);
            let dst = self.slot_ptr(top);
            for i in 0..nargs {
                Value::store(dst.add(i), Value::load(src.add(i)));
            }
        }
        from.set_top(first);
        self.set_top(top + nargs);
        if yci.r().top < top + nargs {
            yci.w().top = top + nargs;
        }
        if !mut_cofuse(4) {
            self.set_ncalls_raw(nc + 1);
        }
        let status = if CORO_RESUME_INL {
            // `raw_run_protected` written out (N2 step 2; keep the two in sync)
            let old = self.ncalls_raw();
            self.tm().prot_depth += 1;
            let r = match prev {
                Some(prev) => Self::fused_body(self, yci, prev, nargs),
                // (`resume_body` of a coroutine that starts; mutant `costart_func_off`: the first argument is called instead)
                None => self.ccall(top - usize::from(!mut_cofuse(32768)), LUA_MULTRET, 0),
            };
            self.tm().prot_depth -= 1;
            self.set_ncalls_raw(old);
            match r {
                Ok(()) => Status::Ok,
                Err(s) => {
                    if self.t().throw_base && self.t().prot_depth == 0 {
                        self.tm().throw_base = false; // caught at the base level
                    }
                    s
                }
            }
        } else {
            self.raw_run_protected(|s| match prev {
                Some(prev) => Self::fused_body(s, yci, prev, nargs),
                None => s.ccall(top - 1, LUA_MULTRET, 0),
            })
        };
        let (status, nres) = if CORO_RESUME_INL && (!is_error(status) || mut_cofuse(1024)) {
            // `resume_finish` without the recoverable-error loop (`precover` does nothing for a status that is not an error)
            debug_assert!(status == self.status());
            let ci = self.ci();
            let nres = if status == Status::Yield {
                ci.r().u2 as usize
            } else {
                self.top() - (ci.r().func + 1)
            };
            (status, nres)
        } else {
            self.resume_finish(status)
        };
        Some((status, nres))
    }

    /// The second part of [`State::resume_fused`]: move the `nres` results (or the error object) of a run that ended with `status` to
    /// `from`.
    #[inline(always)]
    fn resume_fused_results(&mut self, from: &mut State, status: Status, nres: usize) -> ResumeOut {
        if status == Status::Ok || status == Status::Yield {
            if (from.stack_size() as isize) - (from.top().0 as isize) <= (nres + 1) as isize
                && !mut_cofuse(32)
                && !from.check_stack_api(nres + 1)
            {
                let t = self.top() - nres;
                self.set_top(t); // remove results anyway
                return ResumeOut::TooMany;
            }
            let t = self.top();
            let first = t - nres;
            let ftop = from.top();
            // (mutant `cofuse_results_room_skip`: no room check, so the results that do not fit are silently dropped)
            let room = (from.stack_size() as isize) - (ftop.0 as isize) - 1;
            let ncopy = if mut_cofuse(32) && (nres as isize) > room {
                room.max(0) as usize
            } else {
                nres
            };
            let fci = from.ci(); // (`check_stack_api` raises the frame's top too)
            if fci.r().top < ftop + nres + 1 {
                fci.w().top = ftop + nres + 1;
            }
            // SAFETY: `nres` values below `self`'s top; room in `from` checked above.
            unsafe {
                let src = self.slot_ptr(first);
                let dst = from.slot_ptr(ftop);
                for i in 0..ncopy {
                    Value::store(dst.add(i), Value::load(src.add(i)));
                }
            }
            self.set_top(first);
            from.set_top(ftop + ncopy);
            ResumeOut::Ok(ncopy)
        } else {
            self.xmove(from, 1); // move error message
            ResumeOut::Err
        }
    }

    /// The protected part of [`State::resume_fused`]: finish the interrupted `yield` call (`post_call`), the interrupted `OP_CALL`
    /// of `prev` (`finish_op`) and run the coroutine until it yields, returns or fails.
    #[inline(always)]
    fn fused_body(s: &mut State, yci: Ci, prev: Ci, nargs: usize) -> LuaResult<()> {
        s.tm().status = Status::Ok; // mark that it is running (again)
                                    // `post_call(yci, nargs)` (no hook, a plain native frame): the common wanted-result counts inline
        let fw = yci.r().callstatus & (CIST_TBC | CIST_NRESULTS);
        if fw == 1 {
            s.set_top(yci.r().func); // no value wanted
            s.set_ci(prev);
        } else if fw == 2 {
            let v = if nargs == 0 {
                Value::NIL
            } else {
                s.get(s.top() - nargs)
            };
            let f = yci.r().func;
            if !(nargs == 0 && mut_cofuse(16)) {
                s.set(f, v);
            }
            s.set_top(f + 1);
            s.set_ci(prev);
        } else {
            s.post_call(yci, nargs)?; // finish the `yield` call
        }
        // `finish_op` of an `OP_CALL` is empty
        // SAFETY: a Lua frame interrupted by a call has `savedpc - 1` inside its code.
        let inst = Instruction(unsafe { *prev.r().savedpc.sub(1) });
        let call = inst.opcode() == Some(OpCode::Call);
        if !call && !mut_cofuse(8) {
            crate::vm_unsafe::finish_op(s)?;
        }
        let ex = s.g().executor;
        // section 118 (`coent` bit 3): behind a plain `CALL` (no `finish_op`: compiled code's resume point is the instruction behind it), the
        // resumed frame continues in compiled code
        #[cfg(feature = "jit")]
        if call
            && coent() & 8 != 0
            && s.hook_mask() == 0
            && ex as usize == crate::vm::execute as ExecuteFn as usize
        {
            if let Some(r) = Self::co_enter(s, prev) {
                return r;
            }
        }
        if CORO_RUN_DIRECT && ex as usize == crate::vm::execute as ExecuteFn as usize {
            crate::vm_unsafe::run(s, prev)?; // (N2b step 2: `vm::execute` without the indirect call)
        } else {
            ex(s, prev)?; // execute down to the higher C boundary
        }
        s.unroll() // run the rest of the continuation
    }

    /// Section 118: does the Lua frame `prev` of this coroutine have compiled code, and is its resume point inside a loop
    /// ([`resume_in_loop`], cached in `Proto::co_loop`)? Returns `Some(cached_target)` (0 if not yet resolved) when eligible.
    #[cfg(feature = "jit")]
    #[inline(always)]
    fn co_loop_resume(&self, prev: Ci) -> Option<usize> {
        let cl = self.get(prev.r().func).as_lclosure()?;
        let p = cl.proto();
        if (p.jit.get() as usize) <= 1 {
            return None;
        }
        let pc = prev.r().savedpc as usize;
        let c = p.co_loop.get();
        if c == pc {
            return Some(p.co_target.get());
        }
        if c == pc | 1 {
            return None;
        }
        let ok = resume_in_loop(p.code(), (pc - p.code_ptr() as usize) / 4);
        // (`pc | 1`: known not to be inside a loop; code addresses are 4-aligned)
        p.co_target.set(0);
        p.co_loop.set(if ok { pc } else { pc | 1 });
        ok.then_some(0)
    }

    /// Section 118 (`coent` bit 3): the resumed frame `prev` continues in compiled code at its resume point, entered through the JIT's lean
    /// entry ([`crate::jit_hooks::VTable::co_enter`]), then whatever is left runs as [`State::fused_body`] would run it. `None`: no compiled
    /// code at that point (nothing was done). Not with a pending interrupt (the interpreter's `'frame` head does not enter then either).
    #[cfg(feature = "jit")]
    #[inline(never)]
    fn co_enter(s: &mut State, prev: Ci) -> Option<LuaResult<()>> {
        use crate::jit_hooks::CoExit;
        if crate::state::INTERRUPT.load(std::sync::atomic::Ordering::Relaxed) {
            return None;
        }
        let target = s.co_loop_resume(prev)?;
        let vt = crate::jit_hooks::vtable()?;
        let r = match (vt.co_enter)(s, prev, target)? {
            CoExit::Continue => crate::vm_unsafe::run(s, prev),
            CoExit::FrameChanged => {
                let ci = s.ci();
                crate::vm_unsafe::run(s, ci)
            }
            CoExit::Returned => Ok(()),
            CoExit::Error => {
                let e = Err(crate::jit_hooks::take_error(s));
                #[cfg(feature = "jit_trace")]
                crate::vm_unsafe::rec_on_err(s, &e);
                e
            }
            CoExit::Yield => {
                let e = Err(Status::Yield);
                #[cfg(feature = "jit_trace")]
                crate::vm_unsafe::rec_on_err(s, &e);
                e
            }
        };
        Some(r.and_then(|()| s.unroll()))
    }

    /// Section 118 (`coent` bit 4): the call of a `coroutine.wrap` function at `func` with a fixed wanted-result count `nresults` (0..=3) from
    /// compiled code (the tier-1 helper `jit_cowrap2`; `top` ends the arguments, no hook), when its coroutine is suspended in a plain
    /// `coroutine.yield` statement or single-value expression (`fw` 1 / 2) called by a Lua frame that has compiled code: everything of
    /// `native_fast_impl` + `auxwrap` + the fused resume in one function. The C frame of the wrap function is pushed as the native call path
    /// pushes it, the arguments go straight from the resumer's stack into the yield's result slots, the resumed frame is entered through the JIT's
    /// lean entry and a yield back moves the yielded values straight into the resumer's registers. Any other outcome (the coroutine returned,
    /// raised, or yielded through another path) is finished by the generic code (`resume_finish`, `resume_fused_results`, the library's rest, `post_call`).
    /// `None`: not applicable, nothing was modified. `inc`: see the C-call count below (1 from the generic `for`'s helper, bit 5).
    #[cfg(feature = "jit")]
    #[inline(always)]
    pub fn wrap_switch<const RESUME: bool, const FAST: bool>(
        &mut self,
        func: StkId,
        nresults: i32,
        inc: u32,
    ) -> Option<LuaResult<()>> {
        if !(0..=3).contains(&nresults) || self.hook_mask() != 0 {
            return None;
        }
        // (`RESUME`: `coroutine.resume(co, ...)`, the callee checked by the caller; else the wrap function's coroutine)
        let th = if RESUME {
            self.get(func + 1).as_thread()?
        } else {
            let cl = self.get(func).as_cclosure()?;
            if !is_wrap_fn(cl.f) {
                return None;
            }
            cl.upvalue(0).as_thread()?
        };
        if FAST && COSWITCH.load(std::sync::atomic::Ordering::Relaxed) != 0 {
            return self.wrap_switch_hot::<RESUME>(th, func, nresults, inc);
        }
        self.wrap_switch_gen::<RESUME, FAST>(th, func, nresults, inc)
    }

    /// The general direct switch of the coroutine `th` (see [`State::wrap_switch`]; `nresults` in 0..=3, no hook on the resumer).
    #[cfg(feature = "jit")]
    #[inline(never)]
    pub fn wrap_switch_gen<const RESUME: bool, const FAST: bool>(
        &mut self,
        th: Gc<Thread>,
        func: StkId,
        nresults: i32,
        inc: u32,
    ) -> Option<LuaResult<()>> {
        use crate::jit_hooks::CoExit;
        let is_resume = RESUME;
        let mut co = State::from_thread(th);
        if co.hook_mask() != 0 {
            return None;
        }
        let yci = co.ci();
        let ctop = co.top();
        let top = self.top();
        let a0 = func + 1 + usize::from(is_resume); // the first argument
        let nargs = top - a0;
        // `Some(prev)`: resumed behind the yield called by the Lua frame `prev`; `None`: starting (the base frame, its body below `ctop`)
        let resumed = match co.status() {
            // section 120D (`coent` bit 8): a yield frame of tier 1's yield row has the shape tested below by construction
            // (mutant `cofasty_any`: every yield frame is trusted)
            Status::Yield
                if FAST
                    && (yci.r().callstatus & crate::state::CIST_FASTY != 0
                        || mut_cofuse(1 << 20)) =>
            {
                let cs = yci.r().callstatus;
                // SAFETY: the yield row pushed this frame above the Lua frame that called it (`previous` is that frame).
                let prev = unsafe { Ci::from_raw(yci.r().previous) };
                // (mutant `cofasty_fw_one`: an expression yield is given no value)
                let fw = if mut_cofuse(1 << 21) {
                    1
                } else {
                    cs & CIST_NRESULTS
                };
                Some((prev, fw))
            }
            Status::Yield => {
                let fw = yci.r().callstatus & (CIST_TBC | CIST_NRESULTS);
                if yci.r().callstatus & CIST_C == 0 || yci.r().k.is_some() || (fw != 1 && fw != 2) {
                    return None;
                }
                let prev = yci.previous()?;
                if !prev.r().is_lua() {
                    return None;
                }
                // SAFETY: a Lua frame interrupted by a call has `savedpc - 1` inside its code.
                if Instruction(unsafe { *prev.r().savedpc.sub(1) }).opcode() != Some(OpCode::Call) {
                    return None;
                }
                if co
                    .get(prev.r().func)
                    .as_lclosure()
                    .is_none_or(|c| c.proto().jit.get().is_null())
                {
                    return None;
                }
                Some((prev, fw))
            }
            Status::Ok
                if yci.as_ptr() == co.base_ci().as_ptr()
                    && ctop.0 > yci.r().func.0 + 1
                    && (co.stack_size() as isize) - (ctop.0 as isize) > nargs as isize =>
            {
                None
            }
            _ => return None,
        };
        let caller = self.ci();
        let next = caller.r().next;
        // (`inc`: 1 when the caller is the generic `for`, whose `luaD_call` counts the call)
        let nc = get_ccalls(self.ncalls_raw()) + inc;
        if next.is_null()
            || nc >= LUAI_MAXCCALLS
            || (self.stack_size() as isize) - (top.0 as isize) <= LUA_MINSTACK as isize
            || crate::state::INTERRUPT.load(std::sync::atomic::Ordering::Relaxed)
            || self.g().executor as usize != crate::vm::execute as ExecuteFn as usize
        {
            return None;
        }
        let vt = crate::jit_hooks::vtable()?;
        // ---- committed: the C frame of the wrap function (as `native_fast_impl` pushes it)
        // SAFETY: list invariant (a non-null `next` is a valid spare node).
        let ci = unsafe { Ci::from_raw(next) };
        self.set_ci(ci);
        {
            let c = ci.w();
            c.func = func;
            c.callstatus = (nresults + 1) as u32 | CIST_C | CIST_NFAST;
            c.top = top + LUA_MINSTACK;
            c.k = None;
        }
        if let Some((prev, fw)) = resumed {
            // `xmove` of the arguments + `post_call(yci, nargs)` of the yield (`fused_body`'s inline cases): the first argument (or nil)
            // is the yield's one wanted result
            let yf = yci.r().func;
            if fw == 2 {
                let v = if nargs == 0 { Value::NIL } else { self.get(a0) };
                co.set(yf, v);
                co.set_top(yf + 1);
            } else {
                co.set_top(yf);
            }
            co.set_ci(prev);
        } else {
            // starting: the arguments above the body (`xmove`; room checked above)
            for j in 0..nargs {
                let v = self.get(a0 + j);
                co.set(ctop + j, v);
            }
            co.set_top(ctop + nargs);
            if yci.r().top < ctop + nargs {
                yci.w().top = ctop + nargs;
            }
        }
        self.set_top(a0);
        // (mutant `cowsw_ncalls_skip`: the switch does not count as a C call)
        co.set_ncalls_raw(nc + u32::from(!mut_cofuse(524288)));
        co.tm().prot_depth += 1;
        let Some((prev, _)) = resumed else {
            // (`resume_body` of a coroutine that starts)
            let r = Self::co_start(&mut co, ctop - 1);
            return Some(
                self.wrap_switch_end::<RESUME>(co, func, nresults, nc, nargs, ci, caller, r),
            );
        };
        co.tm().status = Status::Ok;
        // (a resume point behind the last loop runs in the interpreter: the entry costs more than the rest of the run)
        let ent = match co.co_loop_resume(prev) {
            Some(target) => (vt.co_enter)(&mut co, prev, target),
            None => None,
        };
        let r = match ent {
            // (section 121D, `coent` bit 9: the yield row's own exit `Yield` recorded no status)
            Some(x @ (CoExit::Error | CoExit::Yield)) => {
                let e = if x == CoExit::Yield {
                    Status::Yield
                } else {
                    crate::jit_hooks::take_error(&mut co)
                };
                #[cfg(feature = "jit_trace")]
                crate::vm_unsafe::rec_on_err::<()>(&mut co, &Err(e));
                if e == Status::Yield && self.hook_mask() == 0 {
                    // the common end: a yield back from compiled code
                    co.tm().prot_depth -= 1;
                    co.set_ncalls_raw(nc + 1);
                    if co.t().throw_base && co.t().prot_depth == 0 {
                        co.tm().throw_base = false; // caught at the base level
                    }
                    // the yielded values (`u2` of the yield's frame) straight into the resumer's registers (`moveresults` for `nresults`)
                    let n = co.ci().r().u2 as usize;
                    let first = co.top() - n;
                    self.co_place(&co, func, nresults, first, n, is_resume);
                    co.set_top(first);
                    self.set_top(func + nresults as usize);
                    self.set_ci(caller);
                    return Some(Ok(()));
                }
                Err(e)
            }
            Some(CoExit::Returned) => co.unroll(),
            None | Some(CoExit::Continue) => Self::co_run(&mut co, prev),
            Some(CoExit::FrameChanged) => {
                let c = co.ci();
                Self::co_run(&mut co, c)
            }
        };
        Some(self.wrap_switch_end::<RESUME>(co, func, nresults, nc, nargs, ci, caller, r))
    }

    /// Section 156J (`coswitch`): [`State::wrap_switch_gen`] for a coroutine suspended in the yield row's frame (`CIST_FASTY`, the `FAST`
    /// case): the same steps in the same order with every thread field read once into a local (the generic function reloads `self`'s thread
    /// pointer, the stack base and the counters after each store through the stack) and the common end (a yield back from compiled code)
    /// inline. Any other case (a start, another yield frame) is the generic function, before anything was modified.
    #[cfg(feature = "jit")]
    #[inline(always)]
    fn wrap_switch_hot<const RESUME: bool>(
        &mut self,
        th: Gc<Thread>,
        func: StkId,
        nresults: i32,
        inc: u32,
    ) -> Option<LuaResult<()>> {
        use crate::jit_hooks::CoExit;
        let mut co = State::from_thread(th);
        let cth = co.th_ptr();
        // SAFETY: ST1 (a live thread); plain field reads.
        let (chook, cstatus, cci) = unsafe {
            let t = &*cth;
            (t.hookmask, t.status, t.ci)
        };
        // SAFETY: ST4 (`ci` is never null).
        let yci = unsafe { Ci::from_raw(cci) };
        let cs = yci.r().callstatus;
        // (mutant `cofasty_any`: every yield frame is trusted)
        if (chook != 0 && !mut_cofuse(1 << 22))
            || cstatus != Status::Yield
            || (cs & CIST_FASTY == 0 && !mut_cofuse(1 << 20))
        {
            return self.wrap_switch_gen::<RESUME, true>(th, func, nresults, inc);
        }
        let sth = self.th_ptr();
        // SAFETY: as above.
        let (sbase, sci, stop, sncalls, ssize, sg) = unsafe {
            let t = &*sth;
            (t.stack.as_ptr(), t.ci, t.top, t.ncalls, t.stack_size, t.g)
        };
        // SAFETY: the yield row pushed this frame above the Lua frame that called it (`previous` is that frame).
        let prev = unsafe { Ci::from_raw(yci.r().previous) };
        // (mutant `cofasty_fw_one`: an expression yield is given no value)
        let fw = if mut_cofuse(1 << 21) {
            1
        } else {
            cs & CIST_NRESULTS
        };
        let a0 = func + 1 + usize::from(RESUME);
        let nargs = stop - a0;
        // SAFETY: a frame of the resumer (ST4).
        let caller = unsafe { Ci::from_raw(sci) };
        let next = caller.r().next;
        let nc = get_ccalls(sncalls) + inc;
        // SAFETY: `g` outlives all threads (ST1).
        let ex = unsafe { (*sg).executor };
        if next.is_null()
            || (nc >= LUAI_MAXCCALLS && !mut_cofuse(1 << 23))
            || (ssize as isize) - (stop.0 as isize) <= LUA_MINSTACK as isize
            || crate::state::INTERRUPT.load(std::sync::atomic::Ordering::Relaxed)
            || ex as usize != crate::vm::execute as ExecuteFn as usize
        {
            return None;
        }
        let vt = crate::jit_hooks::vtable()?;
        // ---- committed (as in the generic function)
        // SAFETY: list invariant (a non-null `next` is a valid spare node).
        let ci = unsafe { Ci::from_raw(next) };
        {
            let c = ci.w();
            c.func = func;
            c.callstatus = (nresults + 1) as u32 | CIST_C | CIST_NFAST;
            c.top = stop + LUA_MINSTACK;
            c.k = None;
        }
        let yf = yci.r().func;
        // SAFETY: the coroutine's own stack, `yf` is a live slot (its yield frame's function slot); the resumer's argument slot `a0` is live
        // when `nargs > 0`.
        unsafe {
            let cbase = (*cth).stack.as_ptr();
            if fw == 2 {
                let v = if nargs == 0 {
                    Value::NIL
                } else {
                    Value::load(sbase.add(a0.0))
                };
                Value::store(cbase.add(yf.0), v);
                (*cth).top = yf + 1;
            } else {
                (*cth).top = yf;
            }
            (*cth).ci = prev.as_ptr();
            (*sth).ci = ci.as_ptr();
            (*sth).top = a0;
            // (mutant `cowsw_ncalls_skip`: the switch does not count as a C call)
            (*cth).ncalls = nc + u32::from(!mut_cofuse(524288));
            (*cth).prot_depth += 1;
            (*cth).status = Status::Ok;
        }
        // (a resume point behind the last loop runs in the interpreter: the entry costs more than the rest of the run)
        let ent = match co.co_loop_resume(prev) {
            Some(target) => (vt.co_enter)(&mut co, prev, target),
            None => None,
        };
        let r = match ent {
            Some(x @ (CoExit::Error | CoExit::Yield)) => {
                let e = if x == CoExit::Yield {
                    Status::Yield
                } else {
                    crate::jit_hooks::take_error(&mut co)
                };
                #[cfg(feature = "jit_trace")]
                crate::vm_unsafe::rec_on_err::<()>(&mut co, &Err(e));
                // SAFETY: as above (the hook mask of the resumer is read again: the coroutine ran).
                if e == Status::Yield && (unsafe { (*sth).hookmask } == 0 || mut_cofuse(1 << 24)) {
                    // the common end: a yield back from compiled code
                    // SAFETY: as above.
                    unsafe {
                        (*cth).prot_depth -= 1;
                        (*cth).ncalls = nc + 1;
                        if (*cth).throw_base && (*cth).prot_depth == 0 {
                            (*cth).throw_base = false; // caught at the base level
                        }
                    }
                    let n = co.ci().r().u2 as usize;
                    let first = co.top() - n;
                    self.co_place(&co, func, nresults, first, n, RESUME);
                    // SAFETY: as above.
                    unsafe {
                        (*cth).top = first;
                        (*sth).top = func + nresults as usize;
                        (*sth).ci = caller.as_ptr();
                    }
                    return Some(Ok(()));
                }
                Err(e)
            }
            Some(CoExit::Returned) => co.unroll(),
            None | Some(CoExit::Continue) => Self::co_run(&mut co, prev),
            Some(CoExit::FrameChanged) => {
                let c = co.ci();
                Self::co_run(&mut co, c)
            }
        };
        Some(self.wrap_switch_end::<RESUME>(co, func, nresults, nc, nargs, ci, caller, r))
    }

    /// Section 118 (`coent` bit 5): the generic `for`'s call of a `coroutine.wrap` iterator at `func` (its `luaD_call` counts the call);
    /// section 120D (`coent` bit 8): with the trusted yield-row frames.
    #[cfg(feature = "jit")]
    #[inline(always)]
    pub fn wrap_switch_for(&mut self, func: StkId, nresults: i32) -> Option<LuaResult<()>> {
        if coent() & 256 != 0 {
            self.wrap_switch::<false, true>(func, nresults, 1)
        } else {
            self.wrap_switch::<false, false>(func, nresults, 1)
        }
    }

    /// Section 118: `moveresults` of the `n` values at `first` of the coroutine `co` for `nresults` wanted values at `func` (`is_resume`:
    /// `true` first, as `coroutine.resume` returns).
    #[cfg(feature = "jit")]
    #[inline(always)]
    fn co_place(
        &mut self,
        co: &State,
        func: StkId,
        nresults: i32,
        first: StkId,
        n: usize,
        is_resume: bool,
    ) {
        if !mut_cofuse(131072 | 262144) {
            if is_resume && nresults == 2 && n == 1 {
                self.set(func, Value::TRUE);
                self.set(func + 1, co.get(first));
                return;
            }
            if !is_resume && nresults == 1 && n == 1 {
                self.set(func, co.get(first));
                return;
            }
        }
        let off = usize::from(is_resume);
        for j in 0..nresults as usize {
            let v = if j < off {
                // (mutant `cowsw_true_skip`: the first value instead of `true`)
                if mut_cofuse(131072) && n > 0 {
                    co.get(first)
                } else {
                    Value::TRUE
                }
            } else if j - off < n {
                co.get(first + (j - off))
            } else if mut_cofuse(262144) {
                continue; // (mutant `cowsw_nil_pad_skip`: the slot keeps what it had)
            } else {
                Value::NIL
            };
            self.set(func + j, v);
        }
    }

    /// Section 118: a coroutine `s` starts: its body at `f` is called (out of line).
    #[cfg(feature = "jit")]
    #[inline(never)]
    fn co_start(s: &mut State, f: StkId) -> LuaResult<()> {
        s.ccall(f, LUA_MULTRET, 0)
    }

    /// Section 118: the interpreter runs the coroutine `s` from its frame `ci` and the rest of its continuation (out of line: the hot path of
    /// [`State::wrap_switch`] stays small).
    #[cfg(feature = "jit")]
    #[inline(never)]
    fn co_run(s: &mut State, ci: Ci) -> LuaResult<()> {
        crate::vm_unsafe::run(s, ci)?;
        s.unroll()
    }

    /// Cold completion of a direct inline tier-1 coroutine switch (`Op::CallCo`) when the coroutine exited
    /// with something other than a plain unhooked yield (return, error, budget exhaustion, hook, frame change).
    #[cfg(feature = "jit")]
    #[allow(clippy::too_many_arguments)]
    pub fn wrap_switch_finish<const RESUME: bool>(
        &mut self,
        mut co: State,
        func: StkId,
        nresults: i32,
        nc: u32,
        nargs: usize,
        ci: Ci,
        caller: Ci,
        exit_code: u32,
    ) -> LuaResult<()> {
        let r = match exit_code {
            x if x == crate::jit_hooks::YIELD_EXIT_CODE => {
                #[cfg(feature = "jit_trace")]
                crate::vm_unsafe::rec_on_err::<()>(&mut co, &Err(Status::Yield));
                Err(Status::Yield)
            }
            x if x == crate::jit_hooks::JitExit::Error as u32 => {
                let e = crate::jit_hooks::take_error(&mut co);
                #[cfg(feature = "jit_trace")]
                crate::vm_unsafe::rec_on_err::<()>(&mut co, &Err(e));
                Err(e)
            }
            x if x == crate::jit_hooks::JitExit::Returned as u32 => co.unroll(),
            _ => {
                let c = co.ci();
                Self::co_run(&mut co, c)
            }
        };
        self.wrap_switch_end::<RESUME>(co, func, nresults, nc, nargs, ci, caller, r)
    }

    /// The end of [`State::wrap_switch`]: the protected run of the coroutine `co` ended with `r` (out of line).
    #[cfg(feature = "jit")]
    #[allow(clippy::too_many_arguments)]
    #[inline(never)]
    fn wrap_switch_end<const RESUME: bool>(
        &mut self,
        mut co: State,
        func: StkId,
        nresults: i32,
        nc: u32,
        nargs: usize,
        ci: Ci,
        caller: Ci,
        r: LuaResult<()>,
    ) -> LuaResult<()> {
        let is_resume = RESUME;
        co.tm().prot_depth -= 1;
        co.set_ncalls_raw(nc + 1);
        let status = match r {
            Ok(()) => Status::Ok,
            Err(s) => {
                if co.t().throw_base && co.t().prot_depth == 0 {
                    co.tm().throw_base = false; // caught at the base level
                }
                s
            }
        };
        if (status == Status::Yield || status == Status::Ok) && self.hook_mask() == 0 {
            // the yielded values (`u2` of the yield's frame) or the body's results straight into the resumer's registers (`moveresults` for
            // `nresults`; `resume_fused_results` + `post_call` without the copy through the resumer's top)
            let c = co.ci();
            let n = if status == Status::Yield {
                c.r().u2 as usize
            } else {
                co.top() - (c.r().func + 1)
            };
            let first = co.top() - n;
            self.co_place(&co, func, nresults, first, n, is_resume);
            co.set_top(first);
            self.set_top(func + nresults as usize);
            self.set_ci(caller);
            return Ok(());
        }
        // anything else: the generic rest of the fused resume, the library function and the native call path
        let (status, nres) = if !is_error(status) {
            let c = co.ci();
            let nres = if status == Status::Yield {
                c.r().u2 as usize
            } else {
                co.top() - (c.r().func + 1)
            };
            (status, nres)
        } else {
            co.resume_finish(status)
        };
        let n = match co.resume_fused_results(self, status, nres) {
            ResumeOut::Ok(n) if is_resume => {
                // `true` + the `n` values: shift them up one slot (room for `n + 1` was checked by `resume_fused_results`)
                let t = self.top();
                let first = t - n;
                for j in (0..n).rev() {
                    let v = self.get(first + j);
                    self.set(first + j + 1, v);
                }
                self.set(first, Value::TRUE);
                self.set_top(t + 1);
                Ok(n + 1)
            }
            ResumeOut::Ok(n) => Ok(n),
            out => {
                // SAFETY: registered by the library (the wrap function exists, so the library is open).
                let rest: CoroRestFn = unsafe {
                    std::mem::transmute::<usize, CoroRestFn>(
                        REST_FN.load(std::sync::atomic::Ordering::Relaxed),
                    )
                };
                rest(self, co, nargs, out, is_resume)
            }
        };
        n.and_then(|n| self.post_call(ci, n))
    }

    /// `lua_closethread`: reset the thread, closing its pending to-be-closed variables. Returns
    /// the final status (with the error object at stack index 1 on error).
    pub fn close_thread(&mut self, from: Option<&State>) -> Status {
        let nc = from.map_or(0, |f| get_ccalls(f.ncalls_raw()));
        self.set_ncalls_raw(nc);
        let st = self.status();
        self.reset_thread(st)
    }

    /// `lua_xmove`: move the top `n` values of this stack to the top of `to`'s stack.
    pub fn xmove(&mut self, to: &mut State, n: usize) {
        if self.th_ptr() == to.th_ptr() {
            return;
        }
        let first = self.top() - n;
        for i in 0..n {
            let v = self.get(first + i);
            to.push(v);
        }
        self.set_top(first);
    }
}

impl State {
    /// `lua_checkstack`: ensure `n` free slots, `false` (no error raised) if impossible.
    pub fn check_stack_api(&mut self, n: usize) -> bool {
        let ok = if (self.stack_size() as isize) - (self.top().0 as isize) > n as isize {
            true
        } else {
            matches!(self.grow_stack(n, false), Ok(true))
        };
        if ok {
            let need = self.top() + n;
            let ci = self.ci();
            if ci.r().top < need {
                ci.w().top = need;
            }
        }
        ok
    }

    /// Are `self` and `other` the same thread?
    pub fn same_thread(&self, other: &State) -> bool {
        self.th_ptr() == other.th_ptr()
    }

    /// `lua_gettop` of this thread's base frame or current frame: number of values above the
    /// current function.
    pub fn frame_top(&self) -> usize {
        self.top() - (self.ci().r().func + 1)
    }
}
