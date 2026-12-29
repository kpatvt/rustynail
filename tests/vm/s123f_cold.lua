-- Section 123F (`t1exit` bit 3): tier 1's rare template code out of line. Arithmetic and comparisons whose operands mix integers and
-- floats (both orders, register and constant operands, types that change between calls of the same function), and call sites whose
-- callee is a Lua function, a light C function, a C closure (a `coroutine.wrap` function) or a table with `__call`, switching between
-- them at one site. Every result goes into a checksum that the interpreter must reproduce.
local out = {}

local function arith(a, b)
  local s = a + b
  local d = a - b
  local m = a * b
  local q = a / b
  local f = a // b
  local r = a % b
  local p = a ^ 2
  local lt, le, eq = a < b, a <= b, a == b
  return s, d, m, q, f, r, p, lt, le, eq
end

local function arithk(a)
  return a + 1.5, a - 2, a * 0.25, a // 3, a % 2.5, 7 - a, 2.5 * a, a < 3.5, a <= 4, a == 2
end

local vals = { 3, 2.5, -4, -0.75, 7, 1e15, 2 ^ 53, -6, 0.5, 9 }
local h = 0
for round = 1, 60 do
  for i = 1, #vals do
    local a = vals[i]
    local b = vals[(i + round) % #vals + 1]
    if b == 0 then b = 1 end
    local r = { arith(a, b) }
    for k = 1, 7 do
      local v = r[k]
      if v == v and v ~= math.huge and v ~= -math.huge then h = (h * 31 + math.floor(v * 1000) % 1000003) % 2147483647 end
      h = (h + (math.type(v) == "integer" and 1 or 2)) % 2147483647
    end
    for k = 8, 10 do h = (h * 3 + (r[k] and 1 or 0)) % 2147483647 end
    local q = { arithk(a) }
    for k = 1, 7 do
      local v = q[k]
      h = (h * 17 + math.floor(v * 100) % 1000003 + (math.type(v) == "integer" and 5 or 7)) % 2147483647
    end
    for k = 8, 10 do h = (h * 5 + (q[k] and 1 or 0)) % 2147483647 end
  end
end
out[#out + 1] = "arith " .. h

-- loops whose accumulators switch from integer to float midway
local function mixsum(n, step)
  local s, t = 0, 1
  for i = 1, n do
    s = s + step
    t = t * 1 + i
    if i == n // 2 then step = step + 0.5 end
    if s > t then s = s - t end
  end
  return s, t
end
local acc = 0
for k = 1, 300 do
  local s, t = mixsum(40, k % 3)
  acc = acc + s + t
end
out[#out + 1] = string.format("mix %.3f", acc)

-- call sites with changing callee kinds
local function lua_f(x, y) return x + (y or 0) end
local callme = setmetatable({}, { __call = function(self, x, y) return x * 2 + (y or 0) end })
local co = coroutine.wrap(function(x)
  while true do x = coroutine.yield(x + 1) end
end)
local callees = { lua_f, math.abs, callme, co, string.len, lua_f, tostring, callme }
local function site(f, x)
  local r = f(x, 1)
  return r
end
local c = 0
for round = 1, 200 do
  for i = 1, #callees do
    local f = callees[i]
    local x = (round * i) % 50 - 25
    if f == string.len or f == tostring then x = tostring(x) end
    local r = site(f, x)
    if type(r) == "number" then c = (c * 7 + math.floor(r)) % 1000000007 else c = (c * 7 + #tostring(r)) % 1000000007 end
  end
end
out[#out + 1] = "calls " .. c

-- a call site that sees only C functions, then only Lua functions
local function apply(f, v) return f(v) end
local s2 = 0
for i = 1, 3000 do
  local f = i < 1500 and math.floor or function(v) return v * 3 end
  s2 = s2 + apply(f, i + 0.5)
end
out[#out + 1] = "apply " .. s2

for i = 1, #out do print(out[i]) end
