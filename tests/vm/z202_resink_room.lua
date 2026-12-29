-- docs/JIT_TRACE.md section 202BK: a side trace that replays (re-sinks) tables of its parent and inlines more recursion levels than the parent's
-- entry checks promised room for checks its room itself. The failing room check used to take the entry-failure path (tier 1 at the start pc), which
-- restores nothing: the sunk table was still in the parent's replay words and its slot held a stale value (`attempt to index a function value`). A
-- collection (`shrink_ci` frees spare `CallInfo` nodes) makes the check fail. The check now fails through the first `BUDGET`'s snapshot.

local function newclass()
  local C = {}
  C.__index = C
  return C
end

-- (1) the shape of tests/vm/e6_00_lazy_side_entry.lua case 5: the sunk table is the receiver of the recursion
local T = newclass()
local P = newclass()
function P:leaf(n) if n == 0 then return 3 end return self:leaf(n - 1) + 1 end
function T:tree(n)
  if n == 0 then
    local p = self.peer
    if p then return p:leaf(3) end
    return 1
  end
  return self:tree(n - 1) + self:tree(n - 1)
end
local s1 = 0
for it = 1, 60 do
  local o = setmetatable({ peer = (it % 3 == 0) and setmetatable({}, P) or nil }, T)
  s1 = s1 + o:tree(5)
  if it % 4 == 0 then collectgarbage() end
end
print("receiver", s1)

-- (2) the sunk table has fields that the recursion reads (replay words) and the rare path inlines a deeper recursion of another class
local V = newclass()
local Q = newclass()
function Q:deep(n, k) if n == 0 then return self.z + k end return self:deep(n - 1, k + 1) + 1 end
function V:walk(n)
  if n == 0 then
    local q = self.q
    if q then return q:deep(4, self.x) end
    return self.x + self.y
  end
  return self:walk(n - 1) + self:walk(n - 1)
end
local s2 = 0
for it = 1, 80 do
  local o = setmetatable({ x = it, y = it * 2, q = (it % 4 == 0) and setmetatable({ z = it }, Q) or nil }, V)
  s2 = s2 + o:walk(4)
  if it % 3 == 0 then collectgarbage() end
end
print("fields", s2)

-- (3) a sunk table passed on to the recursion as an argument
local U = newclass()
function U:run(t, n)
  if n == 0 then
    if t.p then return t.p:leaf(2) + t.a end
    return t.a
  end
  return self:run(t, n - 1) + 1
end
local u = setmetatable({}, U)
local s3 = 0
for it = 1, 90 do
  local t = { a = it, p = (it % 5 == 0) and setmetatable({}, P) or nil }
  s3 = s3 + u:run(t, 6)
  if it % 6 == 0 then collectgarbage() end
end
print("argument", s3)
