//! Library `coroutine` (port of `lcorolib.c`) over `State::resume` / `yield_k`.
#![forbid(unsafe_code)]

use rn_core::coro::ResumeOut;
use rn_core::state::{NativeFn, State};
use rn_core::status::{LuaResult, Status};
use rn_core::value::{Gc, LuaType, Value};

fn getco(st: &mut State) -> LuaResult<State> {
    match st.arg(0).as_thread() {
        Some(t) => Ok(State::from_thread(t)),
        None => Err(st.type_error_arg(1, b"thread")),
    }
}

/// Resumes a coroutine after the fused attempt `out` (`State::resume_fused`: `co.resume_fused(st, narg)`) and finishes `auxresume` (lcorolib.c).
/// `Ok(Some(n))`: `n` results are on top of `st`; `Ok(None)`: an error message was pushed on `st`.
#[inline(always)]
fn auxresume_finish(
    st: &mut State,
    co: &mut State,
    narg: usize,
    out: ResumeOut,
) -> LuaResult<Option<usize>> {
    match out {
        ResumeOut::Ok(n) => Ok(Some(n)),
        ResumeOut::Err => Ok(None),
        ResumeOut::TooMany => {
            st.push_bytes(b"too many results to resume")?;
            Ok(None)
        }
        ResumeOut::Slow => auxresume_slow(st, co, narg),
    }
}

#[inline(never)]
fn auxresume_slow(st: &mut State, co: &mut State, narg: usize) -> LuaResult<Option<usize>> {
    if !co.check_stack_api(narg) {
        st.push_bytes(b"too many arguments to resume")?;
        return Ok(None);
    }
    st.xmove(co, narg);
    let (status, nres) = co.resume(Some(&*st), narg);
    if status == Status::Ok || status == Status::Yield {
        if !st.check_stack_api(nres + 1) {
            let t = co.top() - nres;
            co.set_top(t); // remove results anyway
            st.push_bytes(b"too many results to resume")?;
            return Ok(None);
        }
        co.xmove(st, nres); // move yielded values
        Ok(Some(nres))
    } else {
        co.xmove(st, 1); // move error message
        Ok(None)
    }
}

fn co_resume(st: &mut State) -> LuaResult<usize> {
    if st.coro_nfast() {
        if let Some(th) = st.arg(0).as_thread() {
            // N2b (section 109): called by the native call path: the fused resume inline, the results possibly placed for the caller
            return st.coro_resume_direct(th, true);
        }
    }
    co_resume_lib(st)
}

/// `coroutine.resume` of the library (not called by the native call path, or a bad argument).
#[inline(never)]
fn co_resume_lib(st: &mut State) -> LuaResult<usize> {
    let mut co = getco(st)?;
    let narg = st.nargs() - 1;
    match co.resume_fused(st, narg) {
        ResumeOut::Ok(r) => Ok(resume_true(st, r)),
        out => co_resume_rest(st, co, narg, out),
    }
}

/// `true` + the `r` values that `auxresume` left on top of the stack: shift the values up by one slot (there is room for `r + 1`, checked
/// by `auxresume`), no temporary allocation.
#[inline(always)]
fn resume_true(st: &mut State, r: usize) -> usize {
    if r == 0 {
        st.push(Value::TRUE);
    } else {
        let first = st.top() - r;
        let last = st.get(st.top() - 1);
        st.push(last);
        for i in (0..r - 1).rev() {
            let v = st.get(first + i);
            st.set(first + i + 1, v);
        }
        st.set(first, Value::TRUE);
    }
    r + 1
}

/// The rest of `co_resume` (slow resume, errors), out of line (N2 step 3).
#[inline(never)]
fn co_resume_rest(st: &mut State, mut co: State, narg: usize, out: ResumeOut) -> LuaResult<usize> {
    match auxresume_finish(st, &mut co, narg, out)? {
        None => {
            let msg = st.pop();
            st.push(Value::FALSE);
            st.push(msg);
            Ok(2) // false + error message
        }
        Some(r) => Ok(resume_true(st, r)),
    }
}

fn auxwrap(st: &mut State) -> LuaResult<usize> {
    if st.coro_nfast() {
        let func = st.ci().r().func;
        if let Some(th) = st
            .get(func)
            .as_cclosure()
            .and_then(|cl| cl.upvalue(0).as_thread())
        {
            // N2b (section 109): called by the native call path: the fused resume inline, the results possibly placed for the caller
            return st.coro_resume_direct(th, false);
        }
    }
    auxwrap_lib(st)
}

/// The `auxwrap` of the library (not called by the native call path, or a closure without a coroutine).
#[inline(never)]
fn auxwrap_lib(st: &mut State) -> LuaResult<usize> {
    let func = st.ci().r().func;
    let th = st
        .get(func)
        .as_cclosure()
        .and_then(|cl| cl.upvalue(0).as_thread());
    let Some(th) = th else {
        return Err(st.l_error(b"invalid coroutine function"));
    };
    let mut co = State::from_thread(th);
    let narg = st.nargs();
    // the common case (N2 step 3, `coro_nowrap`): a fused resume that ends in a yield or a return, nothing else on the hot path
    match co.resume_fused(st, narg) {
        ResumeOut::Ok(n) => Ok(n),
        out => auxwrap_rest(st, co, narg, out),
    }
}

/// The rest of `auxwrap` (the slow resume, errors of the coroutine and of the resume itself), out of line so that the hot path keeps its
/// frame small.
#[inline(never)]
fn auxwrap_rest(st: &mut State, mut co: State, narg: usize, out: ResumeOut) -> LuaResult<usize> {
    match auxresume_finish(st, &mut co, narg, out)? {
        Some(r) => Ok(r),
        None => {
            let mut stat = co.status();
            if stat != Status::Ok && stat != Status::Yield {
                // error in the coroutine: close its tbc variables
                stat = co.close_thread(Some(&*st));
                co.xmove(st, 1); // move error message to the caller
            }
            if stat != Status::ErrMem {
                if let Some(s) = st.get(st.top() - 1).as_string() {
                    // error object is a string: add extra info, if available
                    let mut full = st.where_(1);
                    full.extend_from_slice(s.as_bytes());
                    st.pop();
                    st.push_bytes(&full)?;
                }
            }
            Err(st.error_msg()) // propagate error (the object is on top)
        }
    }
}

/// The rest of `auxwrap` / `co_resume` for the direct path of rn-core (N2b, `rn_core::coro::CoroRestFn`).
fn coro_rest(
    st: &mut State,
    co: State,
    narg: usize,
    out: ResumeOut,
    is_resume: bool,
) -> LuaResult<usize> {
    if is_resume {
        co_resume_rest(st, co, narg, out)
    } else {
        auxwrap_rest(st, co, narg, out)
    }
}

fn co_create_aux(st: &mut State) -> LuaResult<Gc<rn_core::state::Thread>> {
    st.check_type(1, LuaType::Function)?;
    let nl = st.new_thread()?;
    let f = st.arg(0);
    st.push(f); // move function to top
    let mut nls = State::from_thread(nl);
    st.xmove(&mut nls, 1); // move function from L to NL
    Ok(nl)
}

fn co_create(st: &mut State) -> LuaResult<usize> {
    co_create_aux(st)?;
    Ok(1)
}

fn co_wrap(st: &mut State) -> LuaResult<usize> {
    let th = co_create_aux(st)?;
    let cl = st.try_alloc(|h| h.new_cclosure(auxwrap, 1))?;
    cl.set_upvalue(st.heap(), 0, Value::thread(th));
    st.push(Value::cclosure(cl));
    st.check_gc();
    Ok(1)
}

fn co_yield(st: &mut State) -> LuaResult<usize> {
    st.yield_nfast() // (N2: the direct yield when called by the native call path, else `yield_k(nargs, 0, None)`)
}

const COS_RUN: usize = 0;
const COS_DEAD: usize = 1;
const COS_YIELD: usize = 2;
const COS_NORM: usize = 3;
const STATNAME: [&str; 4] = ["running", "dead", "suspended", "normal"];

fn auxstatus(st: &State, co: &State) -> usize {
    if st.same_thread(co) {
        return COS_RUN;
    }
    match co.status() {
        Status::Yield => COS_YIELD,
        Status::Ok => {
            if co.get_stack(0).is_some() {
                COS_NORM // it has frames: it is running (it resumed another one)
            } else if co.frame_top() == 0 {
                COS_DEAD
            } else {
                COS_YIELD // initial state
            }
        }
        _ => COS_DEAD, // some error occurred
    }
}

fn co_status(st: &mut State) -> LuaResult<usize> {
    let co = getco(st)?;
    let s = auxstatus(st, &co);
    st.push_str(STATNAME[s])?;
    Ok(1)
}

fn getoptco(st: &mut State) -> LuaResult<State> {
    if st.nargs() == 0 {
        Ok(State::from_thread(st.as_gc()))
    } else {
        getco(st)
    }
}

fn co_yieldable(st: &mut State) -> LuaResult<usize> {
    let co = getoptco(st)?;
    st.push(Value::boolean(co.yieldable()));
    Ok(1)
}

fn co_running(st: &mut State) -> LuaResult<usize> {
    let th = st.as_gc();
    st.push(Value::thread(th));
    let ismain = st.is_main_thread();
    st.push(Value::boolean(ismain));
    Ok(2)
}

fn co_close(st: &mut State) -> LuaResult<usize> {
    #[cfg(not(rustynail_lua54))]
    let mut co = getoptco(st)?;
    #[cfg(rustynail_lua54)]
    let mut co = getco(st)?;
    let status = auxstatus(st, &co);
    match status {
        COS_DEAD | COS_YIELD => {
            let s = co.close_thread(Some(&*st));
            if s == Status::Ok {
                st.push(Value::TRUE);
                Ok(1)
            } else {
                st.push(Value::FALSE);
                co.xmove(st, 1); // move error message
                Ok(2)
            }
        }
        COS_NORM => Err(st.l_error(b"cannot close a normal coroutine")),
        #[cfg(rustynail_lua54)]
        _ => Err(st.l_error(b"cannot close a running coroutine")),
        #[cfg(not(rustynail_lua54))]
        _ => {
            // COS_RUN
            if co.is_main_thread() {
                return Err(st.l_error(b"cannot close main thread"));
            }
            let s = co.close_thread(None); // close itself
                                           // `lua_closethread` throws `s` to the base level when closing itself (`Ok` is a
                                           // "successful" throw that the nearest protected call treats as done)
            Err(st.throw_base_level(s))
        }
    }
}

pub fn open(st: &mut State) -> LuaResult<usize> {
    let lib = st.new_table_sized(0, 8)?;
    st.push(Value::table(lib));
    let funcs: &[(&str, Option<NativeFn>)] = &[
        ("create", Some(co_create)),
        ("resume", Some(co_resume)),
        ("running", Some(co_running)),
        ("status", Some(co_status)),
        ("wrap", Some(co_wrap)),
        ("yield", Some(co_yield)),
        ("isyieldable", Some(co_yieldable)),
        ("close", Some(co_close)),
    ];
    st.set_funcs(lib, funcs)?;
    rn_core::coro::register_resume_fns(auxwrap, coro_rest); // N2b: the direct resume's rest, the tier-1 wrap helper
    Ok(1)
}

/// Section 118: the address of `coroutine.yield` (the trace recorder's stitch at a yield).
pub fn jit_yield_addr() -> usize {
    co_yield as *const () as usize
}

/// Section 118: the address of the C function of every `coroutine.wrap` closure (the trace recorder's stitch at a resume).
pub fn jit_wrap_addr() -> usize {
    auxwrap as *const () as usize
}

/// Section 118: the address of `coroutine.resume` (tier 1's inline row of the direct switch).
pub fn jit_resume_addr() -> usize {
    co_resume as *const () as usize
}

/// Address of `coroutine.status` for the trace recorder.
#[cfg(feature = "jit")]
pub fn jit_coro_status_addr() -> usize {
    co_status as *const () as usize
}

/// Status string of coroutine `co` relative to running state `st`, matching `coroutine.status`.
#[cfg(feature = "jit")]
pub fn jit_coro_status_str(st: &State, co: Value) -> Option<&'static [u8]> {
    let th = co.as_thread()?;
    let co_st = State::from_thread(th);
    let s = auxstatus(st, &co_st);
    Some(STATNAME[s].as_bytes())
}
