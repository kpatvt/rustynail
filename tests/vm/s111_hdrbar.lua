-- Section 111A.4 (`hdrbar`): allocations, insertions and generic stores are barriers of the forward / loop pass at their position: header loads,
-- bounds facts and forwarded values must not survive the barrier that changes them, and must survive the others.

-- 1. constructors read back and passed on: the field stores are forwarded to the loads, the table is real (it is kept)
local keep = {}
local s = 0
for i = 1, 3000 do
  local p = { a = i, b = i * 2 }
  s = s + p.a + p.b
  keep[i % 8 + 1] = p
end
print("ctor", s, keep[1].a, keep[8].b)

-- 2. a constructor's field against the same key of another table (the store of `p.v` is not the value of `q.v`)
local others = {}
for i = 1, 8 do others[i] = { v = 1000 * i } end
s = 0
for i = 1, 3000 do
  local p = { v = i }
  local q = others[i % 8 + 1]
  s = s + q.v - p.v
  keep[i % 8 + 1] = p
end
print("other", s)

-- 3. a table that grows by an insertion while its fields are read through a second reference: the node vector moves at the insertion, the value
-- of `x` changes behind it
local P, Q = {}, {}
local N = 6000
for i = 1, N do local t = { x = i }; P[i] = t; Q[i] = t end
s = 0
for i = 1, N do
  local t, u = P[i], Q[i]
  local a = u.x
  t.y = i
  t.x = a + 1000
  s = s + u.x + t.y
end
print("grow", s, P[N].x, Q[1].y)

-- 4. a fresh table read between its own insertions (its node vector grows from one to two nodes)
s = 0
for i = 1, 3000 do
  local p = {}
  p.a = i
  local a = p.a
  p.b = a + 1
  s = s + p.a + p.b
  keep[i % 8 + 1] = p
end
print("fresh", s, keep[3].b)

-- 5. an array that grows in the loop that reads it (the array part moves when it is resized)
local arr = {}
s = 0
for i = 1, 3000 do
  arr[i] = i
  s = s + arr[i] + arr[(i + 1) // 2]
end
print("array", s, #arr)

-- 6. setmetatable of a fresh table and of a shared one, with lookups through the metatable before and behind
local MT1 = { __index = { tag = 1 } }
local MT2 = { __index = { tag = 2 } }
local shared = setmetatable({}, MT1)
s = 0
for i = 1, 3000 do
  local p = setmetatable({ n = i }, MT1)
  s = s + p.tag + p.n
  local before = shared.tag
  setmetatable(shared, (i % 2 == 0) and MT1 or MT2)
  s = s + before * 10 + shared.tag * 100
  keep[i % 8 + 1] = p
end
print("meta", s, getmetatable(shared) == MT2)

-- 7. string building between table reads (concatenation and tostring are barriers; the table does not change)
local cfg = { pre = "k", n = 0 }
local seen = {}
for i = 1, 2000 do
  local key = cfg.pre .. (i % 37)
  cfg.n = cfg.n + 1
  seen[key] = (seen[key] or 0) + cfg.n
end
local keys = {}
for k in pairs(seen) do keys[#keys + 1] = k end
table.sort(keys)
print("str", #keys, seen.k0, seen.k36, cfg.n)

-- 8. a loop-carried table: each iteration reads the table the previous one made, then makes the next
local cur = { v = 1, w = 2 }
s = 0
for i = 1, 3000 do
  local nxt = { v = cur.w + 1, w = cur.v + i % 3 }
  s = s + cur.v
  keep[i % 8 + 1] = cur
  cur = nxt
end
print("carry", s, cur.v, cur.w)
