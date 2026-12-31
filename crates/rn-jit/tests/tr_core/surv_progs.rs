//! Small programs written for mutants of the full runner that the older programs no longer reach (their recording shape or a later optimisation took
//! another path). Not part of the all-program matrix (`selected`): each is run by the test that names it.

use super::progs::Prog;

pub const SURV_PROGS: &[Prog] = &[
    Prog {
        name: "r1_stale_exit",
        small: false,
        src: r##"
-- an exit of the inner-loop root into the interpreter after carrying links: the slots the outer iteration changed and the root does not
-- (`k`, `base`, `i`) live only in registers, and the exit stub stores them behind the root's stale flag (many `bad` counts: the exit runs its stub)
local fs = { function(x) return x * 2 end, function(x) return x * 3 + 1 end }
local function run(n, m, per, bad)
  local f = fs[1]
  local function setf(k) f = fs[k] end
  local acc, k, c = 0, 1.5, 0
  for i = 1, n do
    setf((i // per) % 2 + 1)
    local base = i * 0.5
    k = k + 0.25
    for j = 1, m do
      acc = acc + f(base + j) + k
      c = c + 1
      if c == bad then return "early", acc, c, k, base, i end
    end
    acc = acc - base
  end
  return "end", acc, c, k
end
for rep = 1, 200 do run(12, 7, 100, -1) end
print(run(12, 7, 100, -1))
print(run(12, 7, 100, 38))
print(run(12, 7, 100, 59))
print(run(12, 7, 3, -1))
print(run(12, 7, 3, 45))
for q = 30, 80, 3 do print(run(12, 7, 100, q)) end
"##,
    },
    Prog {
        name: "r1_demoted_slot",
        small: false,
        src: r##"
-- a slot the side trace never reads is stored by the carry path of the exit stub or not at all
local function work(n, m, bad)
  local sum, scale, base, k = 0.0, 1.5, 0.25, 0
  for i = 1, n do
    scale = scale + 0.25; base = base + 1.0; k = k + 2
    for j = 1, m do
      sum = sum + scale * j + base + k
      if i * 100 + j == bad then return "early", sum, scale, base, k, i end
    end
  end
  return "end", sum, scale, base, k
end
for r = 1, 60 do work(12, 6, -1) end
print(work(12, 6, -1))
print(work(12, 6, 903))
print(work(12, 6, 403))
print(work(12, 6, 1103))
-- a slot only the inner loop writes: its last value must be on the stack when the outer loop ends
local function last(n, m)
  local l, c = 0.0, 0
  for i = 1, n do
    for j = 1, m do l = i * 100 + j + 0.5; c = c + 1 end
  end
  return l, c
end
for r = 1, 60 do last(9, 5) end
print(last(9, 5))
print(last(13, 4))
"##,
    },
    Prog {
        name: "r2_side_room_coro",
        small: false,
        src: r##"
-- R2 in fresh coroutines, which start with a small stack: the side trace's own room check is what keeps its inlined frames inside it

-- R2: side traces that start inside inlined frames and need more stack / spare `CallInfo` nodes than their parent trace checked
-- (rare branches that call an intrinsic or a Lua callee with very many registers); the stack is shrunk by `collectgarbage` between
-- short runs of the hot loop, so the room check at the start of such a side trace fails now and then and must leave through the
-- start snapshot (restoring the virtual frames) instead of running the trace.
local abs, floor = math.abs, math.floor
local B = {}
B.__index = B
local function wide(a, b)
  local a1,a2,a3,a4,a5,a6,a7,a8,a9,a10,a11,a12,a13,a14,a15,a16,a17,a18,a19,a20,a21,a22,a23,a24,a25,a26,a27,a28,a29,a30,a31,a32,a33,a34,a35,a36,a37,a38,a39,a40,a41,a42,a43,a44,a45,a46,a47,a48,a49,a50,a51,a52,a53,a54,a55,a56,a57,a58,a59,a60 = a+1,b-2,a+3,b-4,a+5,b-6,a+7,b-8,a+9,b-10,a+11,b-12,a+13,b-14,a+15,b-16,a+17,b-18,a+19,b-20,a+21,b-22,a+23,b-24,a+25,b-26,a+27,b-28,a+29,b-30,a+31,b-32,a+33,b-34,a+35,b-36,a+37,b-38,a+39,b-40,a+41,b-42,a+43,b-44,a+45,b-46,a+47,b-48,a+49,b-50,a+51,b-52,a+53,b-54,a+55,b-56,a+57,b-58,a+59,b-60
  return a1+a2+a3+a4+a5+a6+a7+a8+a9+a10+a11+a12+a13+a14+a15+a16+a17+a18+a19+a20+a21+a22+a23+a24+a25+a26+a27+a28+a29+a30+a31+a32+a33+a34+a35+a36+a37+a38+a39+a40+a41+a42+a43+a44+a45+a46+a47+a48+a49+a50+a51+a52+a53+a54+a55+a56+a57+a58+a59+a60
end
function B:deep(a, b) local u1, u2 = a, b; return wide(u1, u2) + u2 end
function B:step(dx)
  self.x = self.x + dx
  if self.x > 100 then
    self.x = 100
    self.v = 0 - abs(self.v) - 1
    self.n = self.n + (self:deep(self.x, 3) % 7)
  end
  if self.x < 0 then
    self.x = floor(-self.x / 2)
    self.v = abs(self.v) + 1
    self.n = self.n + (self:deep(self.x, 2) % 5)
  end
  return self.n
end
local b = setmetatable({ x = 0, v = 1, n = 0 }, B)
local function run(m, k)
  local acc = 0
  for i = 1, m do
    acc = (acc + b:step((i * 37 + k) % 41 - 17)) % 1000003
  end
  return acc
end
local tot = 0
for k = 1, 100 do tot = (tot + run(40, k)) % 1000003 end
-- fresh coroutines start with a small stack and few CallInfo nodes: the side trace's own room check is what keeps its slots inside them
for k = 1, 200 do
  local co = coroutine.wrap(function(m, j) return run(m, j) end)
  tot = (tot + co(40, k)) % 1000003
end
print(tot, b.x, b.v, b.n)
"##,
    },
    Prog {
        name: "cp2_side_room_coro",
        small: false,
        src: r##"
-- CP2 in fresh coroutines: the frameless side trace keeps its entry check and must fail it once per new stack

-- CP2: a frameless side trace (the exit is in the root frame, before the rare branch) that inlines a callee with very many registers: it needs far more
-- stack than the loop root checked at its entry, so its own entry check must stay. The stack is shrunk by `collectgarbage` between short runs.
local function wide(a, b)
  local a1,a2,a3,a4,a5,a6,a7,a8,a9,a10,a11,a12,a13,a14,a15,a16,a17,a18,a19,a20,a21,a22,a23,a24,a25,a26,a27,a28,a29,a30,a31,a32,a33,a34,a35,a36,a37,a38,a39,a40,a41,a42,a43,a44,a45,a46,a47,a48,a49,a50,a51,a52,a53,a54,a55,a56,a57,a58,a59,a60 = a+1,b-2,a+3,b-4,a+5,b-6,a+7,b-8,a+9,b-10,a+11,b-12,a+13,b-14,a+15,b-16,a+17,b-18,a+19,b-20,a+21,b-22,a+23,b-24,a+25,b-26,a+27,b-28,a+29,b-30,a+31,b-32,a+33,b-34,a+35,b-36,a+37,b-38,a+39,b-40,a+41,b-42,a+43,b-44,a+45,b-46,a+47,b-48,a+49,b-50,a+51,b-52,a+53,b-54,a+55,b-56,a+57,b-58,a+59,b-60
  return a1+a2+a3+a4+a5+a6+a7+a8+a9+a10+a11+a12+a13+a14+a15+a16+a17+a18+a19+a20+a21+a22+a23+a24+a25+a26+a27+a28+a29+a30+a31+a32+a33+a34+a35+a36+a37+a38+a39+a40+a41+a42+a43+a44+a45+a46+a47+a48+a49+a50+a51+a52+a53+a54+a55+a56+a57+a58+a59+a60
end
local function run(m, k)
  local acc = 0
  for i = 1, m do
    local x = (i * 37 + k) % 41 - 17
    acc = (acc + x) % 1000003
    if x > 15 then acc = (acc + wide(x, 3)) % 1000003 end
  end
  return acc
end
local tot = 0
for k = 1, 100 do tot = (tot + run(40, k)) % 1000003 end
-- fresh coroutines start with a small stack: the side trace's kept entry check is what keeps the inlined callee inside it
for k = 1, 200 do
  local co = coroutine.wrap(function(m, j) return run(m, j) end)
  tot = (tot + co(40, k)) % 1000003
end
print(tot)
"##,
    },
    Prog {
        name: "lz_side_results",
        small: false,
        src: r##"
-- e6_00 cases (2) / (3) with callers that ask for two results where one is returned: a frame left incomplete by the failed room check
-- (`callstatus` never written: every result wanted) shows as a stale second value
local function newclass()
  local C = {}
  C.__index = C
  return C
end

-- (2) register 0 reassigned on a rare path: the side trace of that path inlines the other class's recursion (deeper than its parent)
bad = 0
local W = newclass()
local W2 = newclass()
function W:hop(n)
  if n == 0 then return 1 end
  if self.next and n == 3 then self = self.next end
  local v, extra = self:hop(n - 1)
  if extra ~= nil then bad = bad + 1 end
  return v + 1
end
function W2:hop(n) if n == 0 then return 30 end return self:hop(n - 1) + 4 end
local s2 = 0
for it = 1, 60 do
  local nx = (it % 6 == 0) and setmetatable({}, W2) or nil
  s2 = s2 + setmetatable({ next = nx }, W):hop(6)
end
print("reassign", s2)

-- (3) the same with collections between the recursions and a deeper inlined callee
local s3 = 0
for it = 1, 120 do
  local nx = (it % 4 == 0) and setmetatable({}, W2) or nil
  s3 = s3 + setmetatable({ next = nx }, W):hop(7)
  if it % 3 == 0 then collectgarbage() end
end
print("collect", s3)


print("bad", bad)
"##,
    },
    Prog {
        name: "g154_phi_used",
        small: false,
        src: r##"
-- section 154G: the loop variable is read by the body besides the index, so the rewrite would keep it and save no PHI: the plain loop is kept
local t, u = {}, {}
for i = 1, 100 do t[i] = i * 0.5; u[i] = 0.0 end
local function run(t, u, n)
  local a, last, k = 0.0, 0, 0
  for j = 1, n do a = a + t[j] + j end
  return a, last, k
end
local tot = 0.0
for r = 1, 300 do local a, l, k = run(t, u, 100); tot = tot + a + l + k end
print(tot, t[50], u[50])
"##,
    },
    Prog {
        name: "s112_fwd_field",
        small: false,
        src: r##"
-- a field stored and read back, and a field read twice, in one loop body: the recorder forwards the first and merges the second
local t = { x = 0, y = 3, z = 0 }
local acc = 0
for i = 1, 500 do
  t.x = i
  acc = acc + t.x + t.y
  t.z = acc
  acc = acc + t.y - t.z + acc
end
print(acc, t.x, t.z)
"##,
    },
];
