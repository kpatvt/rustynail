-- Section 121D (`t1ic`): tier 1's inline caches of the constant-key table accesses (GETFIELD / GETTABUP / SELF / SETFIELD /
-- SETTABUP). A cell remembers (node offset, lsizenode) of the last hit; the hit path checks lsizenode and the key in the cached node.
-- Every site below meets tables of the same size with other key layouts, tables that grow or shrink between two visits, keys that
-- are removed and come back elsewhere, absent keys (nil, `__index`), and integer keys whose value is the address of the cached key.
-- The loops run inside coroutine bodies too (tier 1 runs those; the trace recorder does not follow a resumed body).

local out = {}
local function emit(...)
  local t = table.pack(...)
  for i = 1, t.n do t[i] = tostring(t[i]) end
  out[#out + 1] = table.concat(t, " ")
end

-- tables of one size (8 nodes) whose keys sit in different nodes: the same site sees each of them in turn
local function mk(order)
  local t = {}
  for _, k in ipairs(order) do t[k] = k .. "!" end
  return t
end
local shapes = {
  mk { "a", "b", "c", "d", "e", "f", "g" },
  mk { "g", "f", "e", "d", "c", "b", "a" },
  mk { "x", "y", "a", "z", "w", "v" },
  mk { "q", "r", "s", "t", "u", "a" },
  mk { "a" },
  mk { "b", "c" },
  {},
}

local function reads(rounds)
  local acc = {}
  for r = 1, rounds do
    for i = 1, #shapes do
      local t = shapes[(i + r) % #shapes + 1]
      local v1, v2, v3 = t.a, t.b, t.g
      acc[#acc + 1] = tostring(v1) .. tostring(v2) .. tostring(v3)
    end
  end
  return acc
end

local function writes(rounds)
  local n = 0
  for r = 1, rounds do
    for i = 1, #shapes do
      local t = shapes[(i * 3 + r) % #shapes + 1]
      if t.a ~= nil then t.a = "a" .. (r % 5) .. "!" ; n = n + 1 end
      if t.g ~= nil then t.g = "g" .. (r % 3) .. "!" ; n = n + 1 end
    end
  end
  return n
end

for _ = 1, 3 do
  local a = reads(200)
  emit("reads", #a, a[1], a[#a], a[37])
  emit("writes", writes(150), shapes[1].a, shapes[2].g, shapes[4].a)
end

-- a table that grows and shrinks between two visits of a site (rehash moves the key to another node and another size)
local function grow()
  local t = { k = 1 }
  local s = 0
  for i = 1, 300 do
    s = s + t.k
    t.k = t.k + 1
    t["n" .. i] = i                  -- insertion, rehash at powers of two
    if i % 50 == 0 then
      for j = 1, i - 10 do t["n" .. j] = nil end
      t.k = t.k * 2
      collectgarbage()               -- (a later insertion may rehash into a smaller part)
    end
  end
  return s, t.k
end
emit("grow", grow())

-- keys removed and others inserted into the freed nodes (a dead key's node can be taken by a new key)
local function churn()
  local t = { p = 1, q = 2, r = 3, s = 4 }
  local acc = 0
  for i = 1, 400 do
    acc = acc + (t.p or 0) + (t.q or 0) * 3
    if i % 7 == 0 then t.p = nil end
    if i % 11 == 0 then t.q = nil end
    if i % 13 == 0 then t["z" .. (i % 5)] = i end
    if i % 17 == 0 then t.p = i end
    if i % 19 == 0 then t.q = -i end
    t.r = (t.r or 0) + 1
  end
  return acc, t.p, t.q, t.r
end
emit("churn", churn())

-- absent keys: nil results, `__index` tables and functions, `__newindex`
local base = { m = "base-m", n = "base-n" }
local mid = setmetatable({ n = "mid-n" }, { __index = base })
local objs = {
  setmetatable({}, { __index = mid }),
  setmetatable({ m = "own-m" }, { __index = mid }),
  setmetatable({}, { __index = function(_, k) return "fn-" .. k end }),
  { m = "plain-m" },
  {},
}
local function absent(rounds)
  local acc = {}
  for r = 1, rounds do
    local o = objs[r % #objs + 1]
    acc[#acc + 1] = tostring(o.m) .. "/" .. tostring(o.n)
  end
  return table.concat(acc, ",", 1, 12), #acc
end
emit("absent", absent(300))
local log = {}
local guarded = setmetatable({}, { __newindex = function(t, k, v) log[#log + 1] = k .. "=" .. tostring(v); rawset(t, k, v) end })
local function newidx()
  for i = 1, 60 do
    local t = (i % 3 == 0) and guarded or { w = 0 }
    t.w = i
    if i % 9 == 0 then guarded.w = nil end
  end
  return #log, log[1], log[#log]
end
emit("newindex", newidx())

-- integer keys whose value is the address of the key string, in a table of the same size as the one that filled the cell
-- (the key's tag decides)
local function addr(s)
  local p = string.format("%p", s)
  return tonumber(p:sub(3), 16) or tonumber(p, 16)
end
local ka = addr("key")
local function tagcheck()
  local a = { key = "string-key" }
  local b = {}
  if ka then b[ka] = "integer-key" end
  local list = { a, b, a, b, b, a }
  local acc = {}
  for r = 1, 200 do
    local t = list[r % #list + 1]
    acc[#acc + 1] = tostring(t.key)
    local v = 0
    if t.key then v = 1 end
    t.key2 = v                       -- a store site on both shapes (the integer-key table gets the key inserted)
  end
  return acc[1], acc[2], acc[3], acc[#acc], #acc
end
emit("tag", tagcheck())

-- the same in a loop-free function that only tier 1 runs, called from a coroutine body that yields every round (never traced)
local function tc(x) return x.key end
local tcco = coroutine.wrap(function()
  local A = { key = "string-key" }
  local B = {}
  if ka then B[ka] = "integer-key" end
  local bad = 0
  for _ = 1, 400 do
    local u = tc(A)
    local v = tc(B)
    if u ~= "string-key" or v ~= nil then bad = bad + 1 end
    coroutine.yield(bad)
  end
  return bad
end)
local tcbad = 0
for _ = 1, 400 do tcbad = tcco() end
emit("tag-t1", tcbad)
do
  -- (the main chunk's loop: tier 1 runs `tc` until the loop's trace takes over)
  local A2 = { key = "s" }
  local B2 = {}
  if ka then B2[ka] = "int" end
  local bad2 = 0
  for _ = 1, 2000 do
    if tc(A2) ~= "s" then bad2 = bad2 + 1 end
    if tc(B2) ~= nil then bad2 = bad2 + 1 end
  end
  emit("tag-main", bad2)
end

-- methods (`SELF`) on objects of different classes and sizes
local function class(name, extra)
  local c = {}
  c.__index = c
  function c.get(o) return name .. ":" .. tostring(o.v) end
  for i = 1, extra do c["pad" .. i] = i end
  return c
end
local classes = { class("A", 0), class("B", 5), class("C", 12) }
local objects = {}
for i = 1, 9 do
  local o = setmetatable({ v = i }, classes[i % 3 + 1])
  if i % 2 == 0 then o.get = function(self) return "own" .. self.v end end
  objects[i] = o
end
local function methods(rounds)
  local acc = {}
  for r = 1, rounds do
    local o = objects[r % #objects + 1]
    acc[#acc + 1] = o:get()
  end
  return acc[1], acc[2], acc[3], acc[4], acc[#acc], #acc
end
emit("self", methods(300))

-- globals (GETTABUP / SETTABUP on _ENV) while new globals are defined (rehash of the global table)
G_counter = 0
local function globals()
  for i = 1, 400 do
    G_counter = G_counter + 1
    if i % 40 == 0 then _ENV["G_new" .. i] = i end
  end
  return G_counter, G_new400
end
emit("globals", globals())

-- the same sites inside a coroutine body (tier 1)
local co = coroutine.wrap(function()
  for r = 1, 4 do
    local a = reads(50)
    coroutine.yield(#a .. " " .. a[1] .. " " .. a[#a])
    coroutine.yield(writes(40))
    coroutine.yield(select(2, absent(80)))
    coroutine.yield(tagcheck())
    coroutine.yield(methods(60))
    coroutine.yield(churn())
  end
  return "done"
end)
for _ = 1, 25 do emit("co", co()) end

local h = 0
for i = 1, #out do
  for j = 1, #out[i] do h = (h * 31 + out[i]:byte(j)) % 1000000007 end
end
for i = 1, #out do print(out[i]) end
print("hash", h, #out)
