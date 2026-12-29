-- Section 136Q.3 (`snappol`): guards that use the snapshot of an earlier step re-execute the steps in between at an exit. Only reads and arithmetic
-- may be re-executed: a read that runs an `__index` function (it counts its calls) and a store (an increment) lie between a snapshot and a guard
-- that fails now and then (a field that is a number most of the time and a string sometimes). The counts and sums must not change.

local calls = 0
local mt = { __index = function(t, k) calls = calls + 1; return 2 end }

local function mkobjs(n)
  local objs = {}
  for i = 1, n do
    local o = setmetatable({ v = i, cnt = 0, w = 1.5 }, mt)
    if i % 37 == 0 then o.v = "s" .. i end
    objs[i] = o
  end
  return objs
end

local function run(objs)
  local s = 0
  for i = 1, #objs do
    local o = objs[i]
    local a = o.missing      -- `__index` call: impure
    local w = o.w * 2
    local b = o.v            -- number most of the time
    if type(b) == "number" then s = s + a + b + w else s = s + a + w end
  end
  return s
end

local function bump(objs)
  local s = 0
  for i = 1, #objs do
    local o = objs[i]
    o.cnt = o.cnt + 1        -- a store
    local w = o.w + 1
    local b = o.v            -- number most of the time
    if type(b) == "number" then s = s + b + w + o.cnt else s = s + w + o.cnt end
  end
  return s
end

local objs = mkobjs(300)
local t1, t2 = 0, 0
for r = 1, 40 do
  t1 = t1 + run(objs)
  t2 = t2 + bump(objs)
end
local c = 0
for i = 1, #objs do c = c + objs[i].cnt end
print(t1, t2, calls, c)
