//! Section 87 programs (docs/JIT_TRACE.md section 87: the fused back end, `asmfuse`). `s87_fuse_arith`: side traces made of stack loads,
//! integer / float arithmetic and compare guards with many values live at once (spills, reloads, exit maps shared by several guards).

use super::progs::Prog;

pub const S87_PROGS: &[Prog] = &[
    Prog {
        name: "s87_fuse_arith",
        small: false,
        src: r#"
-- side traces made of stack loads, integer / float arithmetic and compare guards (section 87, `asmfuse`): many values live at once in
-- the side branches (spills and reloads), guards sharing a snapshot (pinned exit maps), constants in compares
local s, t, u = 0, 0.5, 7
local a, b, c, d, e, f, g, h = 1, 2, 3, 4, 5, 6, 7, 8
local k1, k2, k3, k4 = 9, 10, 11, 12
local p, q, r, w = 1.25, 2.5, 3.75, 0.125
for o = 1, 6 do
  for i = 1, 300 do
    local m = i & 7
    if m == 0 then
      s = s + i * 2
    elseif m == 3 and o > 3 then
      a, b, c, d = a + i, b ~ i, c - a, d + b
      e, f, g, h = e + c, f ~ d, g + e - f, h + a * 3
      k1, k2, k3, k4 = k1 + e - h, k2 ~ (a + g), k3 + (b & 255), k4 - (c | d)
      s = s + (a ~ b) - (c & d) + (e | f) - g + h + (k1 ~ k2) - (k3 & k4)
      a, b, c, d = a & 0xFFFFF, b & 0xFFFFF, c & 0xFFFFF, d & 0xFFFFF
      e, f, g, h = e & 0xFFFFF, f & 0xFFFFF, g & 0xFFFFF, h & 0xFFFFF
      k1, k2, k3, k4 = k1 & 0xFFFFF, k2 & 0xFFFFF, k3 & 0xFFFFF, k4 & 0xFFFFF
    elseif m == 5 then
      p, q, r, w = p * 0.5 + q * 0.25, q - p * 0.25, r / 2 + w * 0.5, w * 0.5 + p - r * 0.25
      t = t + p * q - r * w
      if t > 1e6 then t = t / 1024 end
    else
      s = s ~ i
    end
    if t < 100.0 then t = t * 1.5 + i else t = t - 99.5 end
    if s > 100000 then s = s - 99991 elseif s < -100000 then s = s + 99989 end
    u = (u * 33 + i) & 0xFFFF
  end
end
print(s, string.format("%.6g %.6g %.6g %.6g %.6g", t, p, q, r, w), u, a, b, c, d, e, f, g, h, k1, k2, k3, k4)
"#,
    },
    Prog {
        name: "s87_fuse_fields",
        small: false,
        src: r#"
-- side traces over table fields (section 87): HREFK / HLOAD pairs, shape guards, field stores, array loads and upvalues, with several guards
-- of one bytecode sharing a snapshot and more values live than registers under `asmfuse=2`
local pts = {}
for i = 1, 64 do pts[i] = {x = i * 0.5, y = i % 7, z = i, w = -i, v = i * 3, name = "p" .. i} end
local acc, cnt, up = 0, 0, 3
local function bump(k) up = up + k end
for o = 1, 40 do
  for i = 1, 64 do
    local p = pts[i]
    if p.y > 3 and o > 2 then
      acc = acc + p.x * p.y - p.z + p.w * 2 + p.v + up
      if p.x + p.z > p.v - p.w and p.y < p.z then cnt = cnt + 1 end
      p.z = p.z + p.y; p.w = p.w - 1
      local q = pts[(i % 64) + 1]
      if q.z > p.z then acc = acc + (q.z - p.z) * q.y else acc = acc - q.w end
    elseif p.y == 2 and o > 4 then
      bump(p.y); p.v = p.v + up % 5
    else
      acc = acc - p.y
    end
  end
  if o % 8 == 0 then for i = 1, 64, 5 do pts[i]["k" .. o] = o end end
end
print(acc, cnt, up, pts[7].z, pts[9].w, pts[13].v)
"#,
    },
    Prog {
        name: "s103_fuse_homes",
        small: false,
        src: r#"
-- side traces whose stack loads live in their stack slots (section 103.1, `fusecov` bit 3 with `sloadhome`): many loaded values that the side
-- branch never writes, copied into other slots (snapshot entries naming the loads), with guards that exit after the copies under register
-- pressure (`asmfuse=2`); the copies are overwritten before the trace ends, so only the exits read the loads from their slots
local out = {}
for o = 1, 8 do
  local a, b, c, d, e, f, g, h = o * 3, o * 5 + 1, o * 7 + 2, o * 11 + 3, o * 13, o * 17, o * 19, o * 23
  local x1, x2, x3, x4, x5, x6 = 0, 0, 0, 0, 0, 0
  local s = 0
  for i = 1, 400 do
    local m = i & 7
    if m == 3 and o > 1 then
      x1, x2, x3, x4 = a, b, c, d
      s = s + e * f - g * h + (a ~ i) + (b & i) - (c | i) + (d ~ e)
      if (i & 16) ~= 0 then s = s + x1 * 2 - x2 else s = s - x3 + x4 end
      x5, x6 = e, h
      if (i & 32) ~= 0 then s = s + (x5 ~ x6) else s = s - g end
      if (i & 64) ~= 0 then s = s + 1 end
      x1, x2, x3, x4 = i, i + 1, 0, 0
    elseif m == 5 then
      x5 = f + g + i
      if x5 > 1000 then s = s - x5 else s = s + h end
    else
      s = s + (i & 3)
    end
  end
  out[#out + 1] = string.format("%d:%d,%d,%d,%d,%d,%d,%d", o, s, x1, x2, x3, x4, x5, x6)
end
print(table.concat(out, " "))
"#,
    },
    Prog {
        name: "s103_iter_fams",
        small: false,
        src: r#"
-- one generic-`for` head (`reduce`) fed by many iterator pipelines (section 103.3, `tfck`): per-iterator families (82.1) whose roots inline the
-- iterator chain (map / filter / take closures, a filter predicate with its own loop), with data-dependent branches inside the iterator frames
local function wrap(f) return f end
local function range(a, b) local i = a - 1; return function() i = i + 1; if i <= b then return i end end end
local function map(src, f) return function() local v = src(); if v ~= nil then return f(v) end end end
local function filter(src, p)
  return function()
    while true do
      local v = src()
      if v == nil then return nil end
      if p(v) then return v end
    end
  end
end
local function take(src, n) local c = 0; return function() if c >= n then return nil end; c = c + 1; return src() end end
local function reduce(it, f, acc) for v in it do acc = f(acc, v) end return acc end
local function add(a, b) return a + b end
local function odd(x) return x % 2 == 1 end
local function prime(n)
  if n < 2 then return false end
  for d = 2, math.floor(math.sqrt(n)) do if n % d == 0 then return false end end
  return true
end
local out = {}
for round = 1, 60 do
  local s = 0
  s = s + reduce(map(range(1, 300), function(x) return x * round end), add, 0)
  s = s + reduce(filter(range(1, 400), odd), add, 0)
  s = s + reduce(take(filter(range(2, 5000), prime), 40 + round), add, 0)
  s = s + reduce(map(filter(range(1, 300), function(x) return x % 3 == round % 3 end), function(x) return x + 1 end), add, 0)
  s = s + reduce(take(map(range(1, 1000), function(x) if x % 7 == 0 then return -x end return x end), 200), add, 0)
  out[#out + 1] = s
end
print(table.concat(out, " "))
"#,
    },
    Prog {
        name: "s107_headadapt",
        small: false,
        src: r#"
-- looping roots of several shapes (section 107, `headadapt`): counted loops, `while` loops with data-dependent branches, nested loops with a call, a float
-- loop and a loop that allocates; with the head variants forced on (`headadapt=4097`, `8194`) every one runs in a copy of its body
local function cnt(n) local s = 0; for i = 1, n do s = s + (i & 7) end; return s end
local function wh(n) local i, s = 0, 0; while i < n do i = i + 1; if i % 3 == 0 then s = s + i else s = s - 1 end end; return s end
local function sq(x) return x * x end
local function nest(n) local s = 0; for i = 1, n do for j = 1, 5 do s = s + sq(j) + i end end; return s end
local function fl(n) local s = 0.0; for i = 1, n do s = s + i * 0.5 - (i % 4) end; return s end
local function alloc(n) local t, s = {}, 0; for i = 1, n do t[#t + 1] = {i, i + 1}; if #t > 50 then t = {} end; s = s + #t end; return s end
local function rep(n) local s, k = 0, 0; repeat k = k + 1; s = s + (k ~ (k >> 2)) until k >= n; return s end
local out = {}
for r = 1, 40 do
  out[#out + 1] = cnt(900 + r) + wh(700 + r) + nest(60 + r) + math.floor(fl(500 + r)) + alloc(300 + r) + rep(400 + r)
end
print(table.concat(out, " "))
"#,
    },
    Prog {
        name: "s107_cut",
        small: false,
        src: r#"
-- one hot loop that allocates temporaries (section 107, `headadapt`): long enough for the loop-head experiment (`headadapt` bit 15 starts it at once) to
-- cut a dozen stays, each of which must enter compiled code again at once (the instructions of the run must not grow)
local function f(n)
  local s = 0
  for i = 1, n do
    local v = { x = i, y = i + 1 }
    local w = { x = v.y, y = v.x + 2 }
    s = s + v.x * w.y - w.x
  end
  return s
end
print(f(600000))
"#,
    },
    Prog {
        name: "s107_sel",
        small: false,
        src: r#"
-- a hot loop that calls a vararg function (section 107, `headadapt`): the loop-head experiment cuts stays inside the inlined callee, whose budget exits
-- must not count towards a side recording
local K = 512
local select = select
local function f(...) return (select(3, ...)) end
local acc = 0
for o = 0, 30000 do
  for k = 1, K do
    acc = acc + f(1, 2, k, 4)
  end
end
print(string.format("%.14g", acc))
"#,
    },
    Prog {
        name: "s103_headfit",
        small: false,
        src: r#"
-- counted loops of a few machine instructions (section 103.2, `headfit`): the bodies are short enough that the head offset decides whether they
-- span one or two 64-byte lines
local function sum(n) local s = 0; for i = 1, n do s = s + i end; return s end
local function fsum(n) local s = 0.5; for i = 1, n do s = s + i * 0.25 end; return s end
local function mix(n) local a, b = 1, 2; for i = 1, n do a = (a + i) & 0xFFFF; b = b ~ a end; return a + b end
local function arr(t) local s = 0; for i = 1, #t do s = s + t[i] end; return s end
local t = {}
for i = 1, 500 do t[i] = i % 13 end
local out = {}
for r = 1, 30 do
  out[#out + 1] = sum(1000 + r) + mix(800 + r) + arr(t) + math.floor(fsum(700 + r))
end
print(table.concat(out, " "))
"#,
    },
];
