-- Section 151A.1 (`fwdnil`): a nil stored to a table location is forwarded to the later load of the same location (array slot and hash
-- field). (1) the towers push/pop path; (2) a loop whose first load sees a value and later ones see the nil it stored (the typed load must
-- exit, not be replaced); (3) a metatable with __index added after the trace formed (the nil load must see the metamethod); (4) a store of nil
-- through an alias (another table that is the same table at run time); (5) hash field loaded after a nil store with __newindex/__index.
local Disk = {}; Disk.__index = Disk
local function newDisk(size) return setmetatable({ size = size, nxt = nil }, Disk) end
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
function Towers:move(from, to)
  self:push(self:pop(from), to)
  self.moves = self.moves + 1
end
local function run1(n)
  local t = setmetatable({ piles = {}, moves = 0 }, Towers)
  t:push(newDisk(2), 1); t:push(newDisk(1), 1)
  for i = 1, n do t:move(1, 2); t:move(2, 1) end
  return t.moves, t.piles[1] and t.piles[1].size, t.piles[2]
end
for r = 1, 3 do print("towers", r, run1(300 * r)) end

-- (2) the first iteration loads a number, the following ones the nil written at the end of the body
local function run2(n)
  local t = { x = 5, [1] = 7 }
  local s, c = 0, 0
  for i = 1, n do
    local v = t.x
    local w = t[1]
    if v then s = s + v else c = c + 1 end
    if w then s = s + w else c = c + 1 end
    t.x = nil
    t[1] = nil
    if i % 50 == 0 then t.x = i; t[1] = i + 1 end
  end
  return s, c
end
for r = 1, 3 do print("reload", r, run2(400 + r)) end

-- (3) __index appears on a table whose loads were nil; the nil store happens before every load
local function run3(t, n)
  local s = 0
  for i = 1, n do
    t.f = nil
    t[2] = nil
    local a, b = t.f, t[2]
    s = s + (a == nil and 1 or 2) + (b == nil and 10 or 20)
  end
  return s
end
local t3 = { f = 1, 1, 2, 3 }
print("meta", 1, run3(t3, 300))
setmetatable(t3, { __index = function(_, k) return k end })
print("meta", 2, run3(t3, 300))
local t3b = { f = 1, 1, 2, 3 }
print("meta", 3, run3(t3b, 300))
setmetatable(t3b, { __index = { f = 9, [2] = 8 } })
print("meta", 4, run3(t3b, 300))
setmetatable(t3b, nil)
print("meta", 5, run3(t3b, 300))

-- (4) aliases: b may be a
local function run4(a, b, n)
  local s = 0
  for i = 1, n do
    a.v = i
    b.v = nil
    local x = a.v            -- nil when a == b
    s = s + (x or 1000)
    a[1] = i
    b[1] = nil
    s = s + (a[1] or 2000)
  end
  return s
end
local ta, tb = { v = 0, 0 }, { v = 0, 0 }
for r = 1, 3 do
  print("alias", r, run4(ta, tb, 200), run4(ta, ta, 200))
end

-- (5) nil store, then a load under __newindex tables and a changing metatable
local function run5(t, n)
  local s = 0
  for i = 1, n do
    rawset(t, "k", nil)
    t.k = nil
    local x = t.k
    s = s + (x == nil and 1 or 100)
    t.k = i
    s = s + (t.k == i and 1 or 100)
  end
  return s
end
local t5 = {}
print("newidx", 1, run5(t5, 300))
local log = 0
local t6 = setmetatable({}, { __newindex = function(t, k, v) log = log + 1; rawset(t, k, v) end })
print("newidx", 2, run5(t6, 300), log)
