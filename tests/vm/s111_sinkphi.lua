-- Section 111A.5 (`sinkphi`): tables that a loop carries from one iteration to the next are sunk with PHIs of their fields; every exit builds
-- the table of the iteration it leaves in (fields, metatable, identity of the slots that name it).

local V = {}
V.__index = V
local function vec(x, y) return setmetatable({ x = x, y = y }, V) end
function V:add(o) return vec(self.x + o.x, self.y + o.y) end
function V:scale(k) return vec(self.x * k, self.y * k) end
function V:len2() return self.x * self.x + self.y * self.y end

-- 1. the accumulator
local d = vec(0.5, 0.25)
local p = vec(0, 0)
for i = 1, 4000 do p = p:add(d) end
print("acc", p.x, p.y, getmetatable(p) == V, p:len2())

-- 2. exits in the middle of the loop at varying iterations: the table built by the exit is read behind it
local keep = {}
p = vec(1, 2)
local s = 0
for i = 1, 4000 do
  p = p:add(d)
  if i % 613 == 0 then
    keep[#keep + 1] = p
    s = s + p.x * 2 + p.y
    p = p:scale(0.5)
  end
end
print("exits", s, p.x, p.y, #keep, keep[1].x, keep[#keep].y, getmetatable(keep[2]) == V)

-- 3. a field the next iteration does not read (the count), one it reads; no metatable
local c = { n = 0, v = 1.5 }
for i = 1, 4000 do
  c = { n = i, v = c.v + 0.5 }
end
print("count", c.n, c.v)

-- 4. two carried tables, exchanged
local a, b = { v = 1 }, { v = 2 }
for i = 1, 3000 do
  a, b = b, { v = a.v + b.v % 7 }
end
print("swap", a.v, b.v)

-- 5. a string field and an integer field; the string changes rarely
local st = { name = "n0", k = 0 }
for i = 1, 3000 do
  local nm = st.name
  if i % 500 == 0 then nm = "n" .. (i // 500) end
  st = { name = nm, k = st.k + #nm }
end
print("str", st.name, st.k)

-- 6. the carried table is kept in a second local for one iteration (two slots name it)
local cur = vec(0, 1)
local prev = cur
local acc = 0
for i = 1, 3000 do
  prev = cur
  cur = cur:add(d)
  if i % 701 == 0 then acc = acc + prev.x + cur.y end
end
print("prev", acc, prev.x, cur.x, prev ~= cur)

-- 7. the loop leaves through an error raised with the carried table live
local ok, err = pcall(function()
  local q = vec(0, 0)
  for i = 1, 2000 do
    q = q:add(d)
    if i == 1777 then error({ at = i, q = q }) end
  end
  return q
end)
print("err", ok, err.at, err.q.x, err.q.y, getmetatable(err.q) == V)

-- 8. a carried table whose fields change type (the type guard of the field exits; the next table is made by the interpreter)
local m = { v = 1 }
for i = 1, 3000 do
  local nv = m.v + 1
  if i == 2500 then nv = nv + 0.5 end
  m = { v = nv }
end
print("type", m.v, math.type(m.v))

-- 9. the iteration reads a field of the table it has just made (through a function), and keeps the table for the next one: the header loads of
-- the new table are carried by a PHI
local function key(t) return t.value end
local function src(n)
  local i = 0
  return function()
    if i >= n then return nil end
    i = i + 1
    return { t = i, value = (i * 7919) % 1013, tag = "r" }
  end
end
local best, bk
for v in src(4000) do
  local k = key(v)
  if bk == nil or k >= bk - 2000 then best, bk = v, k end
end
print("best", best.t, best.value, best.tag, bk)
local last
local sum = 0
for v in src(4000) do
  if last then sum = sum + key(last) end
  last = v
end
print("last", last.t, last.value, sum)
