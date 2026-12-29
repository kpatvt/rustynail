-- Section 108.3 (`sidestop`): side recordings of a recursive function that reach a loop head without a root trace. `walk` recurses into its
-- children; its first loop gets a trace, and the exits of that loop record the rest of the body, which reaches a second loop (over a shorter list,
-- not hot yet when the side recording starts) and a third one after the recursive call. With the knob the side trace ends at the untraced head with
-- the stitching exit (tier 1 dispatches the head) instead of unrolling the loop; results, errors and recursion depth must not change.

local function mk(depth, w)
  local n = { v = depth * 3 + w, kids = {}, tags = {} }
  if depth > 0 then
    for i = 1, w do n.kids[i] = mk(depth - 1, w) end
  end
  for i = 1, (depth % 3) + 1 do n.tags[i] = i * depth end
  return n
end

local calls = 0
local function walk(n, acc)
  calls = calls + 1
  local s = 0
  for i = 1, #n.kids do
    s = s + n.kids[i].v
  end
  if s % 7 == 3 then s = s + 1 end
  local t = 0
  for i = 1, #n.tags do
    t = t + n.tags[i] * 2
  end
  for i = 1, #n.kids do
    acc = walk(n.kids[i], acc)
  end
  for i = 1, #n.tags do
    if n.tags[i] > 20 then t = t - 1 end
  end
  return acc + s + t
end

-- the raytrace shape: a recursive function whose second loop holds an inner loop of method calls (unrolled, the side trace inlines a callee per
-- inner iteration)
local Obj = {}
Obj.__index = Obj
function Obj:near(x) return (self.v - x) % 5 == 0 end
local objs = {}
for i = 1, 4 do objs[i] = setmetatable({ v = i * 3 }, Obj) end
local lights = { 1, 2 }
local rays = 0
local function shade(x, depth)
  rays = rays + 1
  local hit = 0
  for i = 1, #objs do
    if objs[i]:near(x) then hit = i end
  end
  if hit == 0 then return x % 3 end
  local lit = 0
  for li = 1, #lights do
    local blocked = false
    for i = 1, #objs do
      if objs[i]:near(x + lights[li]) then blocked = true break end
    end
    if not blocked then lit = lit + 1 end
  end
  if depth < 3 then lit = lit + shade(x + hit, depth + 1) end
  return lit
end
local sh = 0
for r = 1, 3 do
  for x = 1, 400 do sh = sh + shade(x, 0) end
end
print(sh, rays)

local root = mk(6, 3)
local total = 0
for r = 1, 12 do
  total = walk(root, total)
end
print(total, calls)

-- a recursive search whose loops run on in the caller after the recursive call returns (the popped side traces reach the caller's loop head)
local function search(lo, hi, depth)
  if depth == 0 or hi - lo < 2 then return lo end
  local mid = (lo + hi) // 2
  local best = search(lo, mid, depth - 1)
  local acc = 0
  for i = lo, mid do acc = acc + (i * 7) % 5 end
  for i = mid, hi do acc = acc + (i * 3) % 4 end
  return best + acc % 3
end
local x = 0
for r = 1, 300 do x = x + search(1, 64 + r % 5, 6) end
print(x)

-- an error raised in the loop reached by the stopped side trace, caught outside, and a traceback through the recursion
local function deep(n, k)
  if n == 0 then
    local s = 0
    for i = 1, k do s = s + i end
    if k == 17 then error("k17") end
    return s
  end
  local v = deep(n - 1, k)
  for i = 1, 3 do v = v + i end
  return v
end
local ok, e, sum = true, nil, 0
for k = 1, 30 do
  local o, r = pcall(deep, 5, k)
  if o then sum = sum + r else ok, e = false, r end
end
print(sum, ok, (tostring(e):gsub("^.-:%d+: ", "")))
