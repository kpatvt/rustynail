-- Section 151A.2 (`dse`): a store followed by another store to the same must-alias address with nothing between that can observe the first
-- is dropped. Everything the first store must stay visible to: (1) a guard that exits between (the interpreter resumes and reads it); (2) a
-- load that may alias (another table / index that is the same at run time); (3) a call / allocation between; (4) stores through different
-- tables that are one table at run time; (5) the towers path (the target pattern); (6) a metamethod that reads the field.
local function run1(t, n)
  -- the exit between the stores: at i % 97 == 0 the branch leaves the trace with t.a holding the first store
  local s = 0
  for i = 1, n do
    t.a = i
    if i % 97 == 0 then s = s + 1000 + t.a end
    t.a = -i
    s = s + 1
  end
  return s, t.a
end
for r = 1, 3 do print("exit", r, run1({ a = 0 }, 400 + r)) end

local function run2(t, u, n)
  local s = 0
  for i = 1, n do
    t[1] = i
    local x = u[1]          -- u may be t: reads the first store
    t[1] = 0
    s = s + x
    t.f = i
    local y = u.f
    t.f = 0
    s = s + y
  end
  return s, t[1], t.f
end
local ta = { 0, f = 0 }
local tb = { 0, f = 0 }
for r = 1, 3 do print("alias", r, run2(ta, tb, 300), run2(ta, ta, 300)) end

local function run3(t, n)
  local s = 0
  for i = 1, n do
    t[1] = i
    local z = { i }         -- allocation between (may run a collection step)
    t[1] = z[1] * 2
    s = s + t[1]
    t.g = i
    s = s + #tostring(i)    -- a call between
    t.g = 7
    s = s + t.g
  end
  return s
end
for r = 1, 3 do print("call", r, run3({ 0, g = 0 }, 300)) end

-- (5) a guard between the stores whose snapshot restores state read by the exit path
local function run4(t, n, k)
  local s = 0
  for i = 1, n do
    t[2] = nil
    t.h = nil
    local v = t[3]
    if v == nil then s = s + 1 else s = s + v end   -- v becomes a number at i == k: exit between
    t[2] = i
    t.h = i
    s = s + t[2] + t.h
    t[3] = (i >= k) and i or nil
  end
  return s, t[2], t.h
end
for r = 1, 3 do print("guard", r, run4({ 0, 0, 0, h = 0 }, 300, 150 + r)) end

-- (6) __index / __newindex observing the first store
local seen = 0
local mt = { __index = function(_, k) seen = seen + 1; return 5 end }
local function run5(t, n)
  local s = 0
  for i = 1, n do
    t.z = nil
    local a = t.z
    t.z = nil
    s = s + (a or 3)
  end
  return s
end
local t5 = {}
print("meta", 1, run5(t5, 300), seen)
setmetatable(t5, mt)
print("meta", 2, run5(t5, 300), seen)

-- (7) towers
local Disk = {}; Disk.__index = Disk
local Towers = {}; Towers.__index = Towers
function Towers:push(disk, pile)
  local top = self.piles[pile]
  if top ~= nil and disk.size >= top.size then error("big") end
  disk.nxt = top
  self.piles[pile] = disk
end
function Towers:pop(pile)
  local top = self.piles[pile]
  if top == nil then error("empty") end
  self.piles[pile] = top.nxt
  top.nxt = nil
  return top
end
local function run6(n)
  local t = setmetatable({ piles = {}, moves = 0 }, Towers)
  t:push(setmetatable({ size = 2 }, Disk), 1); t:push(setmetatable({ size = 1 }, Disk), 1)
  for i = 1, n do
    t:push(t:pop(1), 2); t:push(t:pop(2), 1)
    t.moves = t.moves + 2
  end
  return t.moves, t.piles[1].size, t.piles[2]
end
for r = 1, 3 do print("towers", r, run6(300 * r)) end
