-- Section 102.2 (`gmtid`): `getmetatable(t) == mt` in hot loops, recorded with the identity guard first and the `__metatable` absence proven on
-- `mt`. The shapes: objects with the compared metatable, with another one, with none, non-table values (strings: the string metatable); the
-- compared metatable gains a `__metatable` field mid-loop (then loses it), the compared register changes to another table, the result kept and
-- used after the compare, both operand orders, `~=`, a method-style check inside a callee, and `getmetatable` reached through a local alias.

local getmetatable, setmetatable = getmetatable, setmetatable
-- (each measured call is repeated so that the loops get hot in every trace mode)
local function rep(f, ...)
  local x, y, z
  for _ = 1, 40 do x, y, z = f(...) end
  return x, y, z
end
local A, B = {}, {}
local objs = {}
for i = 1, 60 do
  if i % 7 == 0 then
    objs[i] = setmetatable({}, B)
  elseif i % 11 == 0 then
    objs[i] = {}
  else
    objs[i] = setmetatable({ v = i }, A)
  end
end

-- 1: the plain counting loop; the metatable gains `__metatable` in round 3 and loses it in round 5
local function count(mt)
  local n = 0
  for k = 1, #objs do
    if getmetatable(objs[k]) == mt then n = n + 1 end
  end
  return n
end
for r = 1, 8 do
  if r == 3 then A.__metatable = "locked" end
  if r == 5 then A.__metatable = nil end
  if r == 6 then A.__metatable = A end -- protected, but the field's value is the table itself: the compare stays true
  if r == 7 then A.__metatable = nil end
  print("count", r, rep(count, A), rep(count, B))
end

-- 2: operand order swapped, `~=`, the result used after the compare
local function mixed(mt)
  local a, b, c = 0, 0, 0
  for k = 1, #objs do
    local m = getmetatable(objs[k])
    if mt == m then a = a + 1 end
    if getmetatable(objs[k]) ~= mt then b = b + 1 end
    if m == mt and m.marker then c = c + 1 end
  end
  return a, b, c
end
for r = 1, 6 do
  if r == 4 then A.marker = true end
  print("mixed", r, rep(mixed, A))
end

-- 3: the compared register changes between rounds (another table, then a non-table)
local cur = A
local function cmp_cur()
  local n = 0
  for k = 1, #objs do
    if getmetatable(objs[k]) == cur then n = n + 1 end
  end
  return n
end
for r = 1, 6 do
  if r == 3 then cur = B end
  if r == 5 then cur = "x" end
  print("cur", r, rep(cmp_cur))
end

-- 4: strings and numbers in the array (string metatable, nil)
local vals = {}
for i = 1, 50 do
  vals[i] = (i % 3 == 0) and ("s" .. i) or ((i % 3 == 1) and objs[i] or i)
end
local smt = getmetatable("")
local function kinds()
  local s, a = 0, 0
  for k = 1, #vals do
    if getmetatable(vals[k]) == smt then s = s + 1 end
    if getmetatable(vals[k]) == A then a = a + 1 end
  end
  return s, a
end
for r = 1, 5 do print("kinds", r, rep(kinds)) end

-- 5: an `isinstance` callee, the metatable swapped on some objects mid-run
local function isA(o) return getmetatable(o) == A end
local function countA()
  local n = 0
  for k = 1, #objs do
    if isA(objs[k]) then n = n + 1 end
  end
  return n
end
for r = 1, 6 do
  if r == 3 then setmetatable(objs[1], B) end
  if r == 4 then A.__metatable = false end
  if r == 5 then A.__metatable = nil setmetatable(objs[1], A) end
  print("isA", r, rep(countA))
end
