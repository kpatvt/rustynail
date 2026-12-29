//! Section 140I: v3 traces installed and run as ordinary traces (`RUSTYNAIL_JIT_V3=1`, here `tr3::rec::set_mode(Some(1))` per test
//! thread). Each program runs with the old pipeline (mode 0) and with the v3 core primary (mode 1); the results must be equal and the v3
//! core must have installed traces.
//!
//! * `v3_frameless_loops`: numeric root loops (the `arith` kernel, upvalues, constants, nil / booleans in the body), budget exits.
//! * `v3_frames_and_exits`: inlined method calls through `__index` (`dot`), exits inside the inlined frames (a field changes type, the
//!   table's shape changes, the method is rebound), an error raised in an inlined frame after an exit.
//! * `v3_exitstorm`: the same with every guard failing every third execution (`+exitstorm=3`).
//! * `v3_arrays_and_branches`: array loads, comparisons (integers, floats, a NaN), `TEST` / `TESTSET`, `_ENV` fields.
//! * `v3_fresh_coroutine_frames`: a frameful trace entered in a coroutine whose `CallInfo` list has no spare node (TR6b repairs it) and
//!   left through an exit inside an inlined frame.
//!
//! * `v3_loop_pass` (141L): the loop pass (`tr3::loop_`): loop-carried values in PHIs (integers, floats, several counters), exits from
//!   the loop body with PHI values live (an element changes type, a comparison flips, the loop's end), a slot swap and a type change
//!   across the back edge (the pass is undone: rolled), a local captured by a closure (not purged as dead), hoisted bounds checks
//!   (offsets, negative and larger steps, a loop that runs past the array's end keeps its per-iteration check), nested loops, under
//!   `+exitstorm=3` / `=7` as well. Every program of this file also runs with the loop pass off (`loop_::set_enabled(Some(false))`: the
//!   rolled loop with its writeback).
//!
//! Mutants `v3_writeback_skip`, `v3_frame_slot_off`, `v3_room_ci_skip`.
//! 5.5 only (the v3 recorder's numeric `for` is the 5.5 layout; on 5.4 the knob is inert).
#![cfg(all(feature = "trace", not(rustynail_lua54)))]

use rn_core::state::{LuaState, LUA_MULTRET};
use rn_core::status::Status;
use rn_jit::rt::set_trace;
use rn_jit::t15::runtime::{T15Config, T15Mode};
use rn_jit::tr::cache::{TrConfig, TrMode};
use rn_jit::{Config, Mode};

fn init() {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        assert!(
            rn_jit::register_with_trace_pinned_off(Config::for_mode(Mode::Always)),
            "the compiler must be installed by this test binary"
        );
        rn_jit::tr::install_driver();
        #[cfg(feature = "tr_mutants")]
        rn_jit::tr::mutants::apply_vm_mutants();
    });
}

thread_local! {
    /// 142C: the state takes the process configuration (rnlua's), not `Always` with a hot-loop count of 4.
    static DEFAULT_HOT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn state(storm: Option<u32>) -> LuaState {
    init();
    let mut st: LuaState = rn_std::new_state_with_libs().expect("state");
    rn_jit::set_mode(&mut st, Mode::Always);
    rn_jit::set_t15(&mut st, T15Config::for_mode(T15Mode::Off));
    let mut c = if DEFAULT_HOT.with(std::cell::Cell::get) {
        TrConfig::for_mode(TrMode::On)
    } else {
        let mut c = TrConfig::for_mode(TrMode::Always);
        c.hot_loop = 4;
        c
    };
    c.opts.exitstorm = storm;
    if std::env::var_os("V3RUN_VERBOSE").is_some() {
        c.verbose = 2;
    }
    set_trace(&mut st, c);
    rn_jit::tr::attach_driver(&mut st);
    st
}

/// Runs `src` (a chunk returning one string) in a fresh state with v3 mode `mode`; returns the string and the v3 traces installed.
fn run(src: &str, mode: u8, storm: Option<u32>) -> (String, u64) {
    rn_jit::tr3::rec::set_mode(Some(mode));
    // (143F: the heads that fell back are keyed by prototype address, which a fresh state may reuse)
    rn_jit::tr3::rec::clear_refused();
    let before = rn_jit::tr3::rec::prim_stats().installed;
    let loops0 = rn_jit::tr3::loop_::stats().0;
    let mut st = state(storm);
    assert_eq!(
        st.load_buffer(src.as_bytes(), b"=v3run", None),
        Status::Ok,
        "load"
    );
    let func = st.top() - 1;
    let status = st.pcall(func, LUA_MULTRET, 0);
    let v = st.get(func);
    let out = match v.as_string() {
        Some(s) => String::from_utf8_lossy(s.as_bytes()).into_owned(),
        None => format!("{v:?}"),
    };
    assert_eq!(status, Status::Ok, "mode {mode}: {out}");
    let n = rn_jit::tr3::rec::prim_stats().installed - before;
    rn_jit::tr3::rec::set_mode(None);
    LOOPS_DONE.with(|c| c.set(rn_jit::tr3::loop_::stats().0 - loops0));
    (out, n)
}

thread_local! {
    /// 141L: the loops the loop pass optimised in the last [`run`].
    static LOOPS_DONE: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// The program with the old pipeline, with the v3 core (loop pass on: the loops optimised are returned), with the v3 core and the loop pass
/// off (rolled loops), and with the inline exit stubs off: the results equal, v3 traces installed in the v3 runs.
fn same(src: &str, storm: Option<u32>) -> u64 {
    let (a, _) = run(src, 0, storm);
    let (b, n) = run(src, 1, storm);
    let loops = LOOPS_DONE.with(std::cell::Cell::get);
    if std::env::var_os("V3RUN_VERBOSE").is_some() {
        eprintln!("[v3run] old: {a}\n[v3run] v3:  {b}");
    }
    assert_eq!(a, b, "the v3 traces changed the result");
    assert!(n > 0, "no v3 trace was installed");
    rn_jit::tr3::loop_::set_enabled(Some(false));
    let (c, n2) = run(src, 1, storm);
    rn_jit::tr3::loop_::set_enabled(None);
    assert_eq!(a, c, "the rolled v3 traces changed the result");
    assert!(n2 > 0, "no rolled v3 trace was installed");
    // (141L stage 3: every exit through the generic stub and the handler)
    rn_jit::tr3::asm::set_inline_stubs(Some(false));
    let (e, _) = run(src, 1, storm);
    rn_jit::tr3::asm::set_inline_stubs(None);
    assert_eq!(
        a, e,
        "the v3 traces without inline stubs changed the result"
    );
    // (141L: the per-iteration `POLL` / `BUDGET` instead of the chunked form)
    rn_jit::tr3::asm::set_bh(Some(false));
    let (f, _) = run(src, 1, storm);
    rn_jit::tr3::asm::set_bh(None);
    assert_eq!(
        a, f,
        "the v3 traces without the chunked budget changed the result"
    );
    loops
}

const FRAMELESS: &str = r#"
local out = {}
local function arith(n)
  local s, x = 0, 0.5
  for i = 1, n do
    x = x * 1.0001 + i
    s = s + (x - i * 0.5) / (i + 1)
  end
  return s
end
local t = 0
for r = 1, 20 do t = t + arith(300 + r) end
out[#out + 1] = string.format("%.17g", t)
local up = 3
local function k3(n)
  local s, f, g = 0, nil, true
  for i = 1, n do
    local u = up
    f = false
    g = nil
    s = s + u * 2 - i / 4
  end
  return s, f, g
end
for r = 1, 10 do
  local s, f, g = k3(50 + r)
  out[#out + 1] = tostring(s) .. tostring(f) .. tostring(g)
  up = up + 0.5
end
local acc = 0
for i = 1, 200000 do acc = acc + i * 3 - 1 end
out[#out + 1] = tostring(acc)
return table.concat(out, " ")
"#;

const FRAMES: &str = r#"
local out = {}
local V = {}
V.__index = V
local function vec(x, y, z) return setmetatable({ x = x, y = y, z = z }, V) end
function V:dot(o) return self.x * o.x + self.y * o.y + self.z * o.z end
function V:len2() local r = self:dot(self) return r end
local a, b = vec(1.5, 2.5, 3.5), vec(0.5, -1.25, 2.0)
local function k1(n)
  local s = 0
  for i = 1, n do s = s + a:len2() + b:dot(a) end
  return s
end
for r = 1, 30 do
  out[#out + 1] = tostring(k1(40))
  if r % 5 == 0 then a.y = r end
  if r % 7 == 0 then a.y = r + 0.5 end
  if r % 11 == 0 then b = vec(r, 1, 2) end
  if r % 13 == 0 then a = setmetatable({ x = 1, y = 2, z = 3, w = 4 }, V) end
end
a.z = "q"
local ok, err = pcall(k1, 10)
out[#out + 1] = tostring(ok) .. (tostring(err):gsub("^.-:%d+: ", ""))
a.z = 2
function V:dot(o) return self.x + o.y end
out[#out + 1] = tostring(k1(50))
return table.concat(out, " ")
"#;

const CORO: &str = r#"
local V = {}
V.__index = V
local function vec(x, y, z) return setmetatable({ x = x, y = y, z = z }, V) end
function V:dot(o) return self.x * o.x + self.y * o.y + self.z * o.z end
local a, b = vec(1.5, 2.5, 3.5), vec(0.5, -1.25, 2.0)
local function k1(n)
  local s = 0
  for i = 1, n do s = s + a:dot(b) end
  return s
end
local out = {}
for r = 1, 10 do out[#out + 1] = tostring(k1(30)) end
for r = 1, 6 do
  if r % 2 == 0 then a.x = r else a.x = r + 0.25 end
  local co = coroutine.wrap(function() return k1(20 + r) end)
  out[#out + 1] = tostring(co())
end
return table.concat(out, " ")
"#;

/// Array loads (integer keys in the array part, an element type that changes: re-record), comparisons of integers and floats with both
/// outcomes, `TEST` / `TESTSET`, globals through `_ENV`.
const BRANCHES: &str = r#"
local out = {}
local function A(i, j) local ij = i + j - 1; return 1.0 / (ij * (ij - 1) * 0.5 + i) end
local function Av(x, y, N) for i = 1, N do local a = 0; for j = 1, N do a = a + x[j] * A(i, j) end; y[i] = a end end
local u, v = {}, {}
for i = 1, 60 do u[i] = 1 end
for r = 1, 4 do Av(u, v, 60); Av(v, u, 60) end
out[#out + 1] = string.format("%.12g %.12g", u[1], u[60])
local function br(t, n, lim)
  local s, c, z, k = 0, 0, nil, 0
  for i = 1, n do
    k = k + 1
    if k > 7 then k = 1 end
    local e = t[k]
    if e < lim then s = s + e else s = s - 1 end
    if i >= 50 then c = c + 1 end
    if e == lim then c = c + 10 end
    if e ~= e or e <= lim and i <= 100 then c = c + 0.5 end
    if lim >= e then c = c + 2 end
    z = z or i
    if z then s = s + 0.25 end
    if math.pi > 3 then c = c + 1 end
  end
  return s, c, z
end
local ints, flts = { 1, 2, 3, 4, 5, 6, 7 }, { 0.5, 1.5, 2.5, 3.5, 4.5, 5.5, 0 / 0 }
for r = 1, 8 do
  local s1, c1, z1 = br(ints, 2000 + r, 4)
  local s2, c2, z2 = br(flts, 1500 + r, 2.5)
  out[#out + 1] = string.format("%.6g %.6g %s %.6g %.6g %s", s1, c1, tostring(z1), s2, c2, tostring(z2))
end
ints[3] = 3.0
out[#out + 1] = string.format("%.6g", (br(ints, 300, 4)))
return table.concat(out, " ")
"#;

/// 141C: calls: light C functions with fast paths (int / float / negative / NaN cases), `setmetatable` in a constructor, multi-result calls
/// (`f(g())`, `return a, b`), calls for no / three results, Lua and C tail calls from inlined frames, a C function without a fast path
/// (the stitching end of a long loop body).
const CALLS: &str = r#"
local out = {}
local sqrt, abs, floor, ceil, max, min = math.sqrt, math.abs, math.floor, math.ceil, math.max, math.min
local sin, cos, exp, log = math.sin, math.cos, math.exp, math.log
local V = {}
V.__index = V
local function vec(x, y, z) return setmetatable({ x = x, y = y, z = z }, V) end
function V:add(o) return vec(self.x + o.x, self.y + o.y, self.z + o.z) end
function V:dot(o) return self.x * o.x + self.y * o.y + self.z * o.z end
function V:norm() local l = sqrt(self:dot(self)) return vec(self.x / l, self.y / l, self.z / l) end
local function two(a) return a, a * 2 end
local function three(a) return a end
local function none(a) local _ = a end
local function sub2(a, b) return a - b * 0.5, b end
local function tl(a) return sub2(a + 1, a * 3) end
local function tc(a) return sqrt(a) end
local function cnt2(a, b) return 2 end
local function cntv(...) return select('#', ...) end
local fsel = cnt2
local function k(n, f)
  local s, c = 0, vec(0, 0, 0)
  for i = 1, n do
    local x = i * f - 7.25
    s = s + sqrt(i) + abs(x) + abs(i - 30) + floor(x) + ceil(x) + floor(i) + max(x, i * 1.0) + min(i, 30) + max(1, i, 20)
    s = s + min(x, -x) + sin(x) * cos(x) + exp(-i) + log(i)
    local p, q = two(i)
    local r1, r2, r3 = i, 6, 7
    r1, r2, r3 = three(i)
    none(i)
    s = s + p + q + r1 + (r2 or 0) + (r3 and 1 or 0) + max(two(x)) + select(2, tl(i)) + tc(i) + select('#', two(x)) + tl(i) + fsel(two(x))
    c = c:add(vec(x, i, 1)):norm()
  end
  return s, c.x + c.y + c.z
end
for r = 1, 12 do
  if r == 8 then fsel = cntv end
  local s, d = k(80 + r, r * 0.37)
  out[#out + 1] = string.format("%.10g %.10g", s, d)
end
local nan = 0 / 0
local function mm(n, a, b)
  local s, t = 0, 0
  for i = 1, n do
    s = s + 1 / max(a, b) + 1 / min(b, a) + abs(-0.0)
    t = t + (max(nan, i + 0.5) ~= max(nan, i + 0.5) and 1 or 0) + (min(nan, i + 0.5) ~= min(nan, i + 0.5) and 1 or 0)
  end
  return s, t
end
-- (143I: the sign of a tie in a loop without a guard that depends on it: with 143F's snapshots at need, a failing guard in `mm` exits to
-- the iteration's start and the interpreter recomputes the iteration, so `mm` alone no longer shows swapped operands)
local function mm2(n, a, b)
  local u, w = 0, 0
  for i = 1, n do
    u = u + 1 / max(a, b) + i
    w = w + 1 / min(b, a) + i
  end
  return u, w
end
local s1, t1 = mm(60, -0.0, 0.0)
local s2, t2 = mm(60, 3.5, 1.5)
local u1, w1 = mm2(60, -0.0, 0.0)
out[#out + 1] = string.format("%s %s %s %s %s %s", s1, t1, s2, t2, u1, w1)
local function longbody(n)
  local s = 0
  for i = 1, n do
    local a = i + 1; local b = a * 2; local c = b - 3; local d = c + a; local e = d * b
    local f = e - c; local g = f + d; local h = g * 2; local j = h - e; local m = j + f
    a = a + b; b = b + c; c = c + d; d = d + e; e = e + f; f = f + g; g = g + h
    a = a - 1; b = b - 1; c = c - 1; d = d - 1; e = e - 1; f = f - 1; g = g - 1; h = h - 1
    s = s + m + a + b + c + d + e + f + g + #tostring(i)
  end
  return s
end
for r = 1, 6 do out[#out + 1] = tostring(longbody(40 + r)) end
return table.concat(out, " ")
"#;

/// 141C: operators and loops: `UNM NOT LEN MOD IDIV POW`, the bit operations, `SETUPVAL` (numbers, tables: the barrier), `while` loops
/// (a backward `JMP` to the head), a division by zero in a trace (the interpreter raises it).
const OPS: &str = r#"
local out = {}
local cnt, keep = 0, nil
local function k(n, t, s)
  local acc, b = 0, 0
  for i = 1, n do
    local x = i - 20
    local f = x * 0.75
    acc = acc + (-x) + (-f) + #t + #s + x % 7 + x % -7 + f % 2.5 + f % -2.5 + x // 3 + x // -3 + f // 1.5 + 2 ^ (i % 5)
    acc = acc + (not t and 1 or 2) + (not nil and 1 or 0)
    b = b ~ (i & 0xff) | (i << 0) ~ (~i) ~ (i >> 1)
    cnt = cnt + 1
    keep = { i }
  end
  return acc, b
end
for r = 1, 10 do
  local acc, b = k(70 + r, { 1, 2, 3, r }, "abc")
  out[#out + 1] = string.format("%.10g %d", acc, b)
end
collectgarbage()
out[#out + 1] = tostring(cnt) .. ":" .. tostring(keep[1])
local function w(n)
  local i, s = 0, 0
  while i < n do i = i + 1; s = s + i * 2 end
  return s
end
for r = 1, 8 do out[#out + 1] = tostring(w(100 + r)) end
local function dz(n, d)
  local s = 0
  for i = 1, n do s = s + i % d end
  return s
end
for r = 1, 6 do out[#out + 1] = tostring(dz(50, 7)) end
local ok, err = pcall(dz, 50, 0)
out[#out + 1] = tostring(ok) .. (tostring(err):gsub("^.-:%d+: ", ""))
return table.concat(out, " ")
"#;

/// 141C: stores and allocations: constructors (`NEWTABLE` + `SETFIELD` insertions, `SETLIST`), stores to existing keys of plain tables and of
/// tables with a metatable, array stores, a metatable that gains `__newindex` while the trace runs, an old table receiving new tables
/// across collections (the barrier).
const STORES: &str = r#"
local out = {}
collectgarbage("incremental")
local P = {}
P.__index = P
local obj = setmetatable({ a = 1, b = 2 }, P)
local old = { f = false, n = 0 }
collectgarbage()
local arr = { 1, 2, 3, 4, 5, 6, 7, 8 }
local hits = 0
local function k(n)
  local s = 0
  for i = 1, n do
    local t = { x = i, y = i * 2, i, i + 1, i + 2 }
    t.z = t.x + t[2]
    obj.a = obj.a + 1
    obj.b = t
    old.f = { i, i % 3 }
    old.n = old.n + 1
    arr[(i % 8) + 1] = arr[(i % 8) + 1] + i
    s = s + t.z + t[3] + #t
  end
  return s
end
for r = 1, 12 do
  out[#out + 1] = tostring(k(60 + r))
  collectgarbage("step", 1)
end
collectgarbage()
out[#out + 1] = string.format("%d %d %s %d %d", obj.a, obj.b.x, old.f[2], old.n, arr[3])
local function k2(n)
  for i = 1, n do obj.a = i; obj.c = i; obj.c = nil end
end
k2(50)
P.__newindex = function(t, key, v) hits = hits + 1; rawset(t, key .. "_", v) end
k2(50)
out[#out + 1] = tostring(hits) .. " " .. tostring(obj.c_) .. " " .. tostring(obj.a)
return table.concat(out, " ")
"#;

/// 141C: side traces recorded by v3 from the exits of a v3 root loop (a branch that turns hot, a type that changes), linked back to the
/// root's head through its cell, one ending at the loop's exit test (the count guarded zero).
const SIDES: &str = r#"
local out = {}
local function k(n, m)
  local s, t = 0, 0
  for i = 1, n do
    if i % m == 0 then s = s + i * 2 else s = s + 1 end
    if i > 40 then t = t + 0.5 else t = t + 1 end
  end
  return s, t
end
for r = 1, 40 do
  local s, t = k(60 + r, 2 + r % 3)
  out[#out + 1] = string.format("%d %.1f", s, t)
end
return table.concat(out, " ")
"#;

/// 142C: side traces recorded by v3 below parents of the old recorder: a recursive method family (lazy-aware: the parent's exit continues in
/// the side trace with the lazy frames incomplete; the side's exits complete the region first), and exits inside the parent's inlined frames
/// (virtual frames of the side recording). The root loops fall back to the old recorder at a C call v3 does not record.
const OLD_PARENTS: &str = r#"
local out = {}
local Disk = {}
Disk.__index = Disk
local T = {}
T.__index = T
function T:push(disk, pile)
  local top = self.piles[pile]
  if top ~= nil and disk.size >= top.size then error("big on small") end
  disk.nxt = top
  self.piles[pile] = disk
end
function T:pop(pile)
  local top = self.piles[pile]
  self.piles[pile] = top.nxt
  top.nxt = nil
  return top
end
function T:moveTop(from, to)
  self:push(self:pop(from), to)
  self.moves = self.moves + 1
end
function T:move(disks, from, to)
  if disks == 1 then
    self:moveTop(from, to)
  else
    local other = 3 - from - to
    self:move(disks - 1, from, other)
    self:moveTop(from, to)
    self:move(disks - 1, other, to)
  end
end
for it = 1, 45 do
  local t = setmetatable({ piles = {}, moves = 0 }, T)
  for i = 13, 0, -1 do t:push(setmetatable({ size = i }, Disk), 1) end
  t:move(13, 1, 2)
  out[#out + 1] = tostring(t.moves)
end
local P = {}
P.__index = P
function P:step(i, m)
  if i % m == 0 then self.a = self.a + i * 2 else self.b = self.b + 1 end
  return self.a
end
local function run(n, m)
  local o = setmetatable({ a = 0, b = 0 }, P)
  local s = 0
  for i = 1, n do
    local q = #tostring(i % 3)
    s = s + o:step(i, m) + q
  end
  return s + o.b
end
for r = 1, 60 do out[#out + 1] = tostring(run(80, 2 + r % 3)) end
return table.concat(out, " ")
"#;

#[test]
fn v3_old_parent_sides() {
    DEFAULT_HOT.with(|c| c.set(true));
    let st0 = rn_jit::tr3::rec::prim_stats();
    same(OLD_PARENTS, None);
    let st1 = rn_jit::tr3::rec::prim_stats();
    eprintln!(
        "old-parent sides {} lazy {}",
        st1.old_parent - st0.old_parent,
        st1.lazy_sides - st0.lazy_sides
    );
    assert!(
        st1.old_parent > st0.old_parent,
        "no v3 side trace below an old parent"
    );
    same(OLD_PARENTS, Some(3));
}

/// 142C: side traces that start inside a callee (an exit of an inlined frame of the parent, entered as its own root frame) and return into the
/// caller (`RETF`: the caller's base is lower, its slots are read again, the result lands in the caller's register, the loop links at its head) or
/// replace the root frame by a tail call (`TAILF`); multiple results, a caller that wants none, a closure that is not the recorded one.
const RETF_PROG: &str = r#"
local out = {}
local function leaf(x, m)
  if x % m == 0 then return x * 2 end
  return x + 1
end
local function two(x, m)
  if x % m == 1 then return x, -x end
  return 1, 2
end
local function mid(x, m)
  if x % 3 == 0 then x = x + 1 end
  return leaf(x, m)
end
local function run(n, m)
  local s, t = 0, 0
  for i = 1, n do
    s = s + leaf(i, m) + mid(i, m + 1)
    local a, b = two(i, m)
    t = t + a - b
    leaf(i, 5)
  end
  return s, t
end
for r = 1, 50 do
  local s, t = run(60 + r, 2 + r % 4)
  out[#out + 1] = s .. ":" .. t
end
local f = leaf
leaf = function(x, m) return 7 end
out[#out + 1] = tostring(run(40, 3))
leaf = f
out[#out + 1] = tostring(run(40, 3))
return table.concat(out, " ")
"#;

#[test]
fn v3_retf_tailf() {
    rn_jit::tr3::rec::set_exp(1 | 16);
    let st0 = rn_jit::tr3::rec::prim_stats();
    same(RETF_PROG, None);
    let st1 = rn_jit::tr3::rec::prim_stats();
    eprintln!(
        "retf {} tailf {}",
        st1.retf - st0.retf,
        st1.tailf - st0.tailf
    );
    assert!(st1.installed > st0.installed, "no v3 trace installed");
    same(RETF_PROG, Some(3));
    same(RETF_PROG, Some(7));
    rn_jit::tr3::rec::set_exp(0);
}

/// 142C: library calls with helpers (`string.sub`, `string.byte`, `table.insert`), a field cleared to nil, and an inner loop entered from a side
/// trace (`FORPREP`, the link to the inner loop's trace, an empty inner loop).
const LIB_PROG: &str = r#"
local out = {}
local sub, byte, insert = string.sub, string.byte, table.insert
local text = "abc,def;ghi jklm" .. string.rep("xy", 20)
local function scan(n)
  local acc, parts = 0, {}
  for i = 1, n do
    local k = i % #text + 1
    local c = sub(text, k, k)
    local b = byte(text, k)
    if c == "," then insert(parts, i) else acc = acc + b end
    insert(parts, c)
    if i % 7 == 0 then insert(parts, true) end
  end
  return acc, #parts, parts[3], parts[#parts]
end
for r = 1, 30 do
  local a, n, p3, pl = scan(50 + r)
  out[#out + 1] = a .. ":" .. n .. ":" .. tostring(p3) .. ":" .. tostring(pl)
end
local o = { x = 1, y = 2 }
local function nilf(n)
  local s = 0
  for i = 1, n do
    if o.y == nil then s = s + 1 else s = s + o.x end
  end
  return s
end
out[#out + 1] = tostring(nilf(40))
o.y = nil
out[#out + 1] = tostring(nilf(40))
local function nest(n, m)
  local s = 0
  for i = 1, n do
    if i % 3 == 0 then
      for j = 1, m do s = s + j end
    else
      s = s + 1
    end
  end
  return s
end
for r = 1, 40 do out[#out + 1] = tostring(nest(30 + r, r % 4)) end
return table.concat(out, " ")
"#;

/// 141L: the loop pass (see the module docs).
const LOOPS: &str = r#"
local out = {}
local function k1(n)
  local s, f, c, q = 0, 0.5, 0, 1.0
  for i = 1, n do
    s = s + i
    f = f * 0.999 + i / 3
    c = c + 2
    q = q * 1.0001
  end
  return s, f, c, q
end
for r = 1, 6 do
  local s, f, c, q = k1(500 + r)
  out[#out + 1] = string.format("%d %.12g %d %.12g", s, f, c, q)
end
local function k2(t, n, lim)
  local s, c = 0, 0
  for i = 1, n do
    local e = t[i]
    s = s + e
    if e > lim then c = c + 1 end
  end
  return s, c
end
local t = {}
for i = 1, 300 do t[i] = i % 7 end
for r = 1, 8 do
  if r == 5 then t[200] = 2.5 end
  if r == 7 then t[250] = 2 end
  local s, c = k2(t, 300 - r, 3)
  out[#out + 1] = s .. " " .. c
end
local function k3(n)
  local a, b, s = 1, 2, 0
  for i = 1, n do a, b = b, a; s = s + a * i end
  return a, b, s
end
local function k4(n)
  local x = 0
  for i = 1, n do x = x + 0.5 end
  return x
end
local function k4b(n)
  local a, b = 1, 2.5
  for i = 1, n do a, b = b, a end
  return a + b * 2
end
local function k5(n)
  local x = 0.5
  local get = function() return x end
  local s = 0
  for i = 1, n do x = i * 0.5; s = s + x end
  return s, get()
end
for r = 1, 5 do
  local a, b, s = k3(100 + r)
  local s5, g5 = k5(80 + r)
  out[#out + 1] = a .. " " .. b .. " " .. s .. " " .. k4(90 + r) .. " " .. k4b(70 + r) .. " " .. s5 .. " " .. g5
end
local function k6(t, n)
  local s = 0
  for i = 1, n do
    local e = t[i + 1]
    if e then s = s + t[i] + e end
  end
  return s
end
local function k7(t, n)
  local s = 0
  for i = n, 1, -1 do s = s + t[i] end
  for i = 1, n, 3 do s = s + t[i] * 2 end
  for i = 2, n - 1 do s = s + t[i - 1] - t[i + 1] end
  return s
end
local u = {}
for i = 1, 100 do u[i] = i * 0.5 end
for r = 1, 6 do
  out[#out + 1] = k6(u, 99) .. " " .. k6(u, 100) .. " " .. k7(u, 100 - r)
  if r == 4 then u = { 1, 2, 3 } for i = 4, 100 do u[i] = i end end
end
local function k8(m, n)
  local s = 0
  for i = 1, n do
    local row = m[i]
    for j = 1, n do s = s + row[j] * j end
  end
  return s
end
local m = {}
for i = 1, 30 do m[i] = {} for j = 1, 30 do m[i][j] = i + j * 0.25 end end
for r = 1, 4 do out[#out + 1] = tostring(k8(m, 30 - r)) end
local function k9(n)
  local a, b, o = 0.5, 0, 0
  for i = 1, n do
    o = a
    a = a + i * 0.25
    b = b + o
  end
  return a, b + o
end
local function k10(n, c1, c2, c3, c4, c5, c6, c7, c8, c9, c10, c11)
  local s, t = 0, 0
  for i = 1, n do
    s = s + c1 + c2 + c3 + c4 + c5 + c6 + i
    t = t + c7 + c8 + c9 + c10 + c11 + s + i
  end
  return s, t
end
local function k11(t, n)
  local s, d = 0, 0
  for i = 1, n do
    d = i * 3 + 1
    s = s + t[i]
  end
  return s, d
end
local function k12(t, n)
  local a, b, c, d, cnt = 0, 1, false, 0, 0
  for i = 1, n do
    a = 0.1
    b = nil
    d = i * 0.5
    local e = t[i] + 1
    if b then cnt = cnt + 1 end
    b = e * 2.0
    c = true
  end
  return a, b, c, d, cnt
end
local w = {}
for i = 1, 100 do w[i] = i end
for r = 1, 30 do
  local a, b = k9(70 + r)
  local s, t = k10(60 + r, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11)
  if r == 4 then w[30] = 0.5 end
  local s11, d11 = k11(w, 50 + r)
  local s5, g5 = k5(40 + r)
  local a12, b12, c12, d12, n12 = k12(w, 60 + r)
  out[#out + 1] = a .. " " .. b .. " " .. s .. " " .. t .. " " .. s11 .. " " .. d11 .. " " .. s5 .. " " .. g5
  out[#out + 1] = a12 .. " " .. b12 .. " " .. tostring(c12) .. " " .. d12 .. " " .. n12
end
return table.concat(out, " ")
"#;

/// 143F: float arrays (`rn_core::table::BITFARR`, the old core's `farr`, section 116.4) read by v3 traces without the tag byte: dot
/// products over float arrays, an integer stored into one between two runs (the interpreter clears the bit: the hoisted guard exits and
/// the head re-records with checked loads), a real NaN element (the cold tag check goes back), nil holes (the NaN payload of an empty slot
/// exits), the bit granted by growth (appends from 2 to 40 elements) and lost again, stores of integers by another trace (the old core's
/// or a v3 one), rows of a column walk of which some get integers, mixed integer / float arrays, constant indices.
const FARR: &str = r#"
local out = {}
local function mk(n, f) local t = {} for i = 1, n do t[i] = f(i) end return t end
local function dot(a, b, n) local s = 0.0 for i = 1, n do s = s + a[i] * b[i] end return s end
local a = mk(200, function(i) return i * 0.5 end)
local b = mk(200, function(i) return 1.0 / i end)
for r = 1, 8 do
  out[#out + 1] = string.format("%.12g", dot(a, b, 200 - r))
  if r == 2 then a[50] = 7 end
  if r == 3 then a[50] = 7.5 end
  if r == 4 then b[60] = 0 / 0 end
  if r == 6 then b[60] = 2.0 end
end
local function sumnz(t, n)
  local s, c = 0.0, 0
  for i = 1, n do
    local e = t[i]
    if e then s = s + e else c = c + 1 end
  end
  return s, c
end
local h = mk(100, function(i) return i + 0.25 end)
local hz = mk(100, function(i) return i * 0.75 end)
for r = 1, 7 do
  if r == 3 then h[10] = nil end
  if r == 5 then h[20] = nil; h[10] = 3.5 end
  local s, c = sumnz(h, 100)
  local s2, c2 = sumnz(hz, 96 + r * 4)
  out[#out + 1] = s .. " " .. c .. " " .. s2 .. " " .. c2
end
local function sumg(t, n) local s = 0 for i = 1, n do s = s + t[i] end return s end
local g = { 1.5, 2.5 }
for r = 1, 8 do
  for i = #g + 1, #g + 5 do g[i] = i * 0.75 end
  out[#out + 1] = tostring(sumg(g, #g))
  if r == 6 then g[3] = 4 end
end
local function wr(t, n, v) for i = 1, n do t[i] = v end end
local w = mk(64, function(i) return i * 0.125 end)
for r = 1, 7 do
  out[#out + 1] = tostring(sumg(w, 64))
  if r == 3 then wr(w, 64, 2) end
  if r == 5 then wr(w, 64, 0.5) end
end
local function col(m, n, j)
  local s = 0.0
  for k = 1, n do s = s + m[k][j] * 2.0 end
  return s
end
local m = {}
for i = 1, 24 do m[i] = mk(24, function(j) return i * 0.5 + j end) end
for r = 1, 8 do
  local acc = 0.0
  for j = 1, 24 do acc = acc + col(m, 24, j) end
  out[#out + 1] = string.format("%.10g", acc)
  if r == 3 then m[5][7] = 11 end
  if r == 5 then m[9] = { 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24 } end
end
local mixed = mk(50, function(i) if i % 2 == 0 then return i else return i + 0.5 end end)
local function k3(t)
  local s = 0
  for i = 1, 30 do
    local x = t[3] or 1.0
    s = s + t[1] + x * 0.5 + (t[i] or 0)
  end
  return s
end
local fk = mk(30, function(i) return i * 1.5 end)
for r = 1, 6 do
  out[#out + 1] = tostring(k3(fk)) .. " " .. tostring(sumg(mixed, 50))
  if r == 4 then fk[3] = nil end
end
return table.concat(out, " ")
"#;

/// 143F stage 2: array stores (`SETTABLE` / `SETI` into the array part): copies and shifts (fannkuch), sieve marking, the float-array bit
/// kept by float stores and cleared by integer ones (a reader trace re-records), nil stores with their NaN payload (a reader exits at
/// them), collectable values (the write barrier) with collector steps between the runs, a store an old young table only reachable from
/// an old table (generational mode: the barrier must make the minor collection traverse it), read-after-write in one iteration and
/// across iterations, a store and a load through two keys that are the same slot (may-alias), a table with a metatable and a loop that
/// runs past the array part (not recorded / exits), an index `x + k` against `x + k'` (different slots).
const ASTORES: &str = r#"
local out = {}
local function cp(p, q, n) for i = 2, n do q[i] = p[i] end end
local function shift(p, i) for j = 1, i do p[j] = p[j + 1] end end
local p, q = {}, {}
for i = 1, 40 do p[i] = i; q[i] = 0 end
for r = 1, 8 do
  cp(p, q, 40 - r)
  shift(p, 30)
  p[31] = r
  out[#out + 1] = table.concat(q, ",", 1, 10) .. ";" .. table.concat(p, ",", 1, 8)
end
local function mark(flags, i, N) for j = i * i, N, i do flags[j] = false end end
local function count(flags, N) local c = 0 for i = 2, N do if flags[i] then c = c + 1 end end return c end
local function sieve(N)
  local flags = {}
  for i = 1, N do flags[i] = true end
  for i = 2, 40 do if flags[i] then mark(flags, i, N) end end
  return count(flags, N)
end
for r = 1, 4 do out[#out + 1] = sieve(1500 + r * 37) end
local function fill(t, n, v) for i = 1, n do t[i] = v end end
local function sum(t, n) local s = 0 for i = 1, n do s = s + t[i] end return s end
local f = {}
for i = 1, 64 do f[i] = i * 0.5 end
for r = 1, 8 do
  out[#out + 1] = tostring(sum(f, 64))
  if r == 2 then fill(f, 64, 1.25) end
  if r == 4 then fill(f, 64, 3) end
  if r == 6 then fill(f, 64, 0.75) end
end
local function seti(m, n, v) for i = 1, n do local row = m[i]; row[2] = v end end
local function colsum(m, n, j) local s = 0 for i = 1, n do s = s + m[i][j] end return s end
local rows = {}
for i = 1, 24 do
  local row = {}
  for j = 1, 8 do row[j] = i + j * 0.5 end
  rows[i] = row
end
local rows0 = {}
for i = 1, 24 do rows0[i] = { 1, 2, 3 } end
seti(rows0, 24, 5)
for r = 1, 6 do
  out[#out + 1] = tostring(colsum(rows, 24, 2))
  if r == 3 then seti(rows, 24, 7) end
end
local function clr(t, a, b) for i = a, b do t[i] = nil end end
local function sumnz(t, n)
  local s, c = 0.0, 0
  for i = 1, n do
    local e = t[i]
    if e then s = s + e else c = c + 1 end
  end
  return s, c
end
local g = {}
for i = 1, 80 do g[i] = i + 0.5 end
for r = 1, 7 do
  if r == 3 then clr(g, 10, 20) end
  if r == 5 then fill(g, 30, 2.5) end
  local s, c = sumnz(g, 80)
  out[#out + 1] = s .. " " .. c
end
local function names(t, n, s) for i = 1, n do t[i] = s end end
local function tabs(t, n) for i = 1, n do t[i] = t[n - i + 1] end end
local h, hs = {}, {}
for i = 1, 50 do h[i] = { i }; hs[i] = "" end
for r = 1, 6 do
  names(hs, 10, "x" .. r)
  tabs(h, 50)
  collectgarbage("step", 1)
  local s = 0
  for i = 1, 50 do s = s + h[i][1] * i end
  out[#out + 1] = hs[1] .. hs[10] .. hs[11] .. s
end
local function acc(t, n) for i = 2, n do t[i] = t[i - 1] + t[i] end return t[n] end
local function rw(t, n) local s = 0 for i = 1, n do t[1] = s; s = s + t[1] + i end return s, t[1] end
local function alias(t, n, j, k)
  local s = 0
  for i = 1, n do
    local x = t[j]
    t[k] = i
    s = s + x + t[j]
  end
  return s
end
local function nb(t, n)
  local s = 0
  for i = 1, n do
    local x = t[i + 1]
    t[i] = x * 2
    s = s + t[i + 1] + t[i]
  end
  return s
end
for r = 1, 6 do
  local a = {} for i = 1, 30 do a[i] = i end
  local b = {} for i = 1, 30 do b[i] = i * 0.5 end
  local s1 = rw(a, 20)
  local _, t2 = rw(b, 20)
  out[#out + 1] = acc(a, 30) .. " " .. acc(b, 30) .. " " .. s1 .. " " .. t2 .. " " .. alias(a, 20, 3, 3) .. " " .. alias(b, 20, 4, 5) .. " " .. nb(a, 25)
end
local function cnt(t, n, lim)
  local c = 0
  for i = 1, n do
    t[1] = t[1] + 1
    if i > lim then c = c + 1 end
  end
  return c
end
local tc = { 0 }
for r = 1, 8 do
  local c = cnt(tc, 40, 18 + r)
  out[#out + 1] = c .. ":" .. tc[1]
end
local mt = setmetatable({}, { __newindex = function(t, k, v) rawset(t, k, v * 2) end })
local function st(t, n) for i = 1, n do t[i] = i end end
st(mt, 20)
out[#out + 1] = mt[5] .. " " .. mt[20]
local e = {}
for i = 1, 16 do e[i] = 0 end
local function grow(t, n) for i = 1, n do t[i] = i * 2 end end
for r = 1, 5 do grow(e, 16 + r * 5) end
out[#out + 1] = #e .. " " .. e[#e]
return table.concat(out, " ")
"#;

/// 143F stage 2: the write barrier of a v3 array store in generational mode: an old (black) table gets young tables that only it references;
/// without the barrier the next minor collection frees them (their memory is then reused by new tables).
const BARRIER: &str = r#"
collectgarbage("generational")
local out = {}
local function put(ds, vs, n) for i = 1, n do local d = ds[i]; d[1] = vs[i] end end
local ds = {}
for i = 1, 64 do ds[i] = { false } end
collectgarbage()
collectgarbage()
for r = 1, 12 do
  local vs = {}
  for i = 1, 64 do vs[i] = { r * 100 + i } end
  put(ds, vs, 64)
  vs = nil
  collectgarbage("step", 0)
  local junk = {}
  for i = 1, 300 do junk[i] = { -i } end
  local s = 0
  for i = 1, 64 do s = s + ds[i][1][1] end
  out[#out + 1] = s
  collectgarbage()
end
return table.concat(out, " ")
"#;

#[test]
fn v3_array_stores() {
    let s0 = rn_jit::tr3::rec::prim_stats().astores;
    same(ASTORES, None);
    assert!(
        rn_jit::tr3::rec::prim_stats().astores > s0,
        "no array store was recorded"
    );
    same(ASTORES, Some(3));
    same(ASTORES, Some(7));
    same(BARRIER, None);
    rn_jit::tr3::rec::set_farr(Some(false));
    same(ASTORES, None);
    rn_jit::tr3::rec::set_farr(None);
}

#[test]
fn v3_float_arrays() {
    let f0 = rn_jit::tr3::rec::prim_stats().farr_loads;
    same(FARR, None);
    assert!(
        rn_jit::tr3::rec::prim_stats().farr_loads > f0,
        "no float-array load was recorded"
    );
    same(FARR, Some(3));
    same(FARR, Some(7));
    // (the same programs with the v3 float-array loads off: every element's tag checked)
    rn_jit::tr3::rec::set_farr(Some(false));
    same(FARR, None);
    rn_jit::tr3::rec::set_farr(None);
}

#[test]
fn v3_lib_calls() {
    rn_jit::tr3::rec::set_exp(16);
    same(LIB_PROG, None);
    same(LIB_PROG, Some(3));
    same(LIB_PROG, Some(7));
    rn_jit::tr3::rec::set_exp(0);
}

#[test]
fn v3_loop_pass() {
    assert!(same(LOOPS, None) > 0, "no loop was optimised");
    same(LOOPS, Some(3));
    same(LOOPS, Some(7));
}

/// 143I: loops of the loop pass (141L) with the calls of 141C / 142C in the body: float and integer PHIs live across helper calls
/// (`math.sin` / `sqrt` / `floor`), allocations (`TNEW`) and library helpers (`string.byte` / `sub`) in the body, an element that changes
/// type behind a call (an exit with PHI values live), an array store indexed by the PHI.
const CALL_LOOPS: &str = r#"
local out = {}
local sin, sqrt, floor = math.sin, math.sqrt, math.floor
local function c1(n)
  local s, f, c = 0, 0.25, 0
  for i = 1, n do
    s = s + sin(i * 0.1)
    f = f * 0.5 + sqrt(i)
    c = c + floor(i / 3)
  end
  return s, f, c
end
local function c2(n)
  local acc, last = 0, nil
  for i = 1, n do
    local t = { i, i + 1 }
    acc = acc + t[1] + t[2]
    last = t
  end
  return acc, last[2]
end
local function c3(s, n)
  local k, m = 0, 0
  for i = 1, n do
    local b = s:byte((i % #s) + 1)
    k = k + b
    m = m + #s:sub(1, (i % 5) + 1)
  end
  return k, m
end
local function c4(t, n)
  local s, p = 0.0, 1
  for i = 1, n do
    s = s + sqrt(t[i])
    p = p + i
    t[i] = p * 0.5
  end
  return s, p
end
local tinsert = table.insert
local function c5(n)
  local t, s = { 1 }, 0
  for i = 1, n do
    tinsert(t, i * 2)
    s = s + t[1] + t[i + 1] + t[(i // 2) + 1]
  end
  return s, #t
end
for r = 1, 10 do
  local s5, n5 = c5(100 + 7 * r)
  out[#out + 1] = s5 .. ":" .. n5
end
-- (143I: `while` / `repeat` loops take the loop pass too: float PHIs, an exit in the condition, a branch inside)
local function c6(cr, ci, lim)
  local zr, zi, i = 0.0, 0.0, 0
  while i < lim and zr * zr + zi * zi < 4.0 do zr, zi = zr * zr - zi * zi + cr, 2.0 * zr * zi + ci; i = i + 1 end
  return i, zr
end
local function c7(n)
  local k, w = 0, 0
  repeat
    k = k + 1
    if k % 3 == 0 then w = w + k else w = w - 1 end
  until k >= n
  return k, w
end
for r = 1, 30 do
  local i6, z6 = c6(-0.5 + r * 0.01, 0.3 + r * 0.002, 40 + r)
  local k7, w7 = c7(50 + r)
  out[#out + 1] = string.format("%d %.12g %d %d", i6, z6, k7, w7)
end
for r = 1, 10 do
  local s, f, c = c1(200 + r)
  local acc, l2 = c2(150 + r)
  local k, m = c3("hello world", 120 + r)
  local t = {}
  for i = 1, 100 do t[i] = i * 1.5 end
  if r == 6 then t[70] = 49 end
  local s4, p4 = c4(t, 90 + r)
  out[#out + 1] = string.format("%.12g %.12g %d %d %d %d %d %.12g %d %.12g", s, f, c, acc, l2, k, m, s4, p4, t[50])
end
return table.concat(out, " ")
"#;

#[test]
fn v3_loop_calls() {
    let undo0 = rn_jit::tr3::loop_::stats().1[7];
    let _ = run(CALL_LOOPS, 1, None);
    let n = LOOPS_DONE.with(std::cell::Cell::get);
    // (every loop the pass optimised is assembled with its PHIs: a PHI register live across a call is saved and restored, not evicted;
    // evicting it undoes the loop)
    let undone = rn_jit::tr3::loop_::stats().1[7] - undo0;
    assert!(
        n > 0 && undone == 0,
        "a loop with calls was not assembled with its PHIs ({n} optimised, {undone} undone)"
    );
    same(CALL_LOOPS, None);
    same(CALL_LOOPS, Some(3));
    same(CALL_LOOPS, Some(7));
}

#[test]
fn v3_arrays_and_branches() {
    same(BRANCHES, None);
    same(BRANCHES, Some(7));
}

#[test]
fn v3_frameless_loops() {
    same(FRAMELESS, None);
}

#[test]
fn v3_frames_and_exits() {
    same(FRAMES, None);
}

#[test]
fn v3_exitstorm() {
    same(FRAMELESS, Some(3));
    same(FRAMES, Some(3));
}

#[test]
fn v3_fresh_coroutine_frames() {
    same(CORO, None);
}

#[test]
fn v3_calls() {
    same(CALLS, None);
    same(CALLS, Some(3));
}

#[test]
fn v3_ops() {
    same(OPS, None);
    same(OPS, Some(7));
}

#[test]
fn v3_stores() {
    same(STORES, None);
    same(STORES, Some(3));
}

#[test]
fn v3_sides() {
    same(SIDES, None);
    same(SIDES, Some(3));
}
