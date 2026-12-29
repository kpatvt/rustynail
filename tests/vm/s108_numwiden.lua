-- Section 108.1 (`numwiden`): dynamic numbers. Hot loops over records whose number fields are integers in some records and floats in others, so
-- that one trace sees both subtypes at the same field loads (raytrace's vectors: integer sphere centres, float hit points). Every result is
-- printed with its subtype: integer arithmetic must stay integer (with wrap-around), any float operand makes a float, `-0.0` only where Lua makes
-- one; the values flow into comparisons, `for` loops, `//` and `%`, string.format, table keys, tostring, stores into fields of new and old
-- tables (and back out of them), upvalues, calls and returns.

local mt, fmt, floor = math.type, string.format, math.floor
local maxi, mini = math.maxinteger, math.mininteger

local function show(v)
  if mt(v) == "float" then return fmt("%s:%.17g", "f", v) end
  return fmt("%s:%s", mt(v) and "i" or type(v), tostring(v))
end

local V = {}
V.__index = V
local function vec(x, y, z) return setmetatable({ x = x, y = y, z = z }, V) end
function V:add(o) return vec(self.x + o.x, self.y + o.y, self.z + o.z) end
function V:sub(o) return vec(self.x - o.x, self.y - o.y, self.z - o.z) end
function V:mul(k) return vec(self.x * k, self.y * k, self.z * k) end
function V:dot(o) return self.x * o.x + self.y * o.y + self.z * o.z end

-- the records: integer, float, mixed, zero and negative-zero fields, big integers near 2^53 and the integer limits
local recs = {
  vec(0, 1, 6), vec(-2.2, 0.7, 5), vec(2, 0.5, 4.5), vec(1, 2, 3), vec(0.0, -0.0, 0),
  vec(-1, -0.0, 7), vec(3, 4, 5.0), vec(2 ^ 53, 2 ^ 53 + 1, -2 ^ 53), vec(9007199254740993, -9007199254740993, 1),
  vec(1 << 40, -(1 << 40), 12345), vec(maxi, mini, 1), vec(0.5, 0.25, -0.125),
}

local function digest(t)
  local parts = {}
  for i = 1, #t do parts[#parts + 1] = show(t[i]) end
  return table.concat(parts, " ")
end

-- 1: the vector methods over every pair (sub, add, dot, mul by integer and float scalars), results kept and printed
local function round1()
  local acc = {}
  local o = vec(0, 1.5, -3)
  for n = 1, 30 do
    for i = 1, #recs do
      local a = recs[i]
      local oc = o:sub(a)
      local b = oc:dot(a)
      local c = oc:dot(oc) - a.x * a.x
      local m = a:mul(2):add(a:mul(-1))
      local s = a:sub(a)
      if n == 30 then
        acc[#acc + 1] = show(oc.x) .. show(oc.y) .. show(oc.z) .. show(b) .. show(c)
        acc[#acc + 1] = show(m.x) .. show(m.y) .. show(m.z) .. show(s.x) .. show(s.y) .. show(s.z)
      end
    end
  end
  return table.concat(acc, "\n")
end
print(round1())

-- 2: integer overflow wraps (products and sums of integer fields that leave the 53-bit range: the trace must exit or wrap exactly)
local function round2()
  local out = {}
  for n = 1, 40 do
    for i = 1, #recs do
      local a = recs[i]
      local p = a.x * a.y
      local q = a.x + a.y + a.z
      local r = a.x * a.x * a.x
      local d = a.x - a.y
      if n == 40 then out[#out + 1] = show(p) .. show(q) .. show(r) .. show(d) end
    end
  end
  return table.concat(out, " ")
end
print(round2())

-- 3: comparisons of mixed subtypes, also at and beyond 2^53 (2^53 + 1 as an integer against the float 2^53)
local function round3()
  local cnt = { 0, 0, 0, 0, 0, 0 }
  for n = 1, 50 do
    for i = 1, #recs do
      local a = recs[i]
      local s = a.x + a.y
      if a.x < a.y then cnt[1] = cnt[1] + 1 end
      if a.x == a.z then cnt[2] = cnt[2] + 1 end
      if s <= 9007199254740992 then cnt[3] = cnt[3] + 1 end
      if a.y > 2 ^ 53 then cnt[4] = cnt[4] + 1 end
      if a.x * 1 == a.x then cnt[5] = cnt[5] + 1 end
      if -a.y < 0 then cnt[6] = cnt[6] + 1 end
    end
  end
  return table.concat(cnt, " ")
end
print(round3())

-- 4: integer division and modulo with negative and float operands, float -> integer conversion in numeric for loops, string.format %d of
-- integral floats, table keys 1 vs 1.0, tostring, math.type, floor
local function round4()
  local out = {}
  local keys = {}
  for n = 1, 30 do
    for i = 1, #recs do
      local a = recs[i]
      local u = a.x - a.z
      local v = a.y * 2
      local ok, q = pcall(function() return u // 3, u % -3, v // -2.5, v % 2 end)
      local s = 0
      local lo, hi = a.z - a.z, (a.x - a.x) + 3
      for k = lo, hi do s = s + k end
      local key = a.z - 5
      keys[key] = (keys[key] or 0) + 1
      local f = fmt("%s", u)
      local okd, d = pcall(fmt, "%d", a.z)
      if n == 30 then
        local q1, q2, q3, q4 = (function() return u // 3, u % -3, v // -2.5, v % 2 end)()
        out[#out + 1] = table.concat({ show(q1), show(q2), show(q3), show(q4), show(s), f, tostring(okd) .. ":" .. tostring(d), mt(u) or "", show(floor(v)) }, ",")
      end
    end
  end
  local ks = {}
  for k, c in pairs(keys) do ks[#ks + 1] = show(k) .. "=" .. c end
  table.sort(ks)
  return table.concat(out, "\n") .. "\n" .. table.concat(ks, " ")
end
print(round4())

-- 5: values stored into fields (new tables, an old table, an upvalue), passed through calls and returns, and read back by other code
local box = { v = 0 }
local up = 0
local function pass(x, y) return y - x, x * y end
local function round5()
  local list = {}
  for n = 1, 40 do
    for i = 1, #recs do
      local a = recs[i]
      local d, p = pass(a.x, a.z)
      box.v = d
      up = p
      local t = { d = d, p = p }
      list[i] = t
      if n == 40 then list[i].s = show(t.d) .. show(t.p) .. show(box.v) .. show(up) end
    end
  end
  local out = {}
  for i = 1, #list do out[i] = list[i].s end
  return table.concat(out, " ")
end
print(round5())

-- 6: negative zero: integer products and negations of zero are integer 0, float ones keep their sign (1/x tells)
local function round6()
  local out = {}
  local zs = { vec(0, -1, 3), vec(0.0, -1, 3), vec(-0.0, 1, -3), vec(0, 1, -3) }
  for n = 1, 40 do
    for i = 1, #zs do
      local a = zs[i]
      local p = a.x * a.y
      local m = -a.x
      local s = a.x - a.x
      local w = p + a.x * a.z
      if n == 40 then
        out[#out + 1] = show(p) .. "/" .. tostring(1 / p) .. " " .. show(m) .. "/" .. tostring(1 / m) .. " " .. show(s) .. " " .. show(w) .. "/" .. tostring(1 / w)
      end
    end
  end
  return table.concat(out, "\n")
end
print(round6())

-- 7: a record whose field changes subtype mid-run (integer, then float, then integer again), read in a hot loop
local function round7()
  local r = vec(1, 2, 3)
  local acc = 0
  local seen = {}
  for n = 1, 300 do
    if n == 100 then r.x = 1.5 end
    if n == 200 then r.x = 7 end
    local v = r.x * r.y + r.z
    acc = acc + v
    seen[mt(v)] = (seen[mt(v)] or 0) + 1
  end
  return show(acc) .. " " .. tostring(seen.integer) .. " " .. tostring(seen.float)
end
print(round7())
print(digest({ recs[8].x + 1, recs[9].x - 1, recs[11].x + 1, recs[11].y - 1 }))
