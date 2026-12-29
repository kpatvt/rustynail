-- Section 102.3 (`cloop` bit 1): counted loops whose peeled body carries values from one iteration to the next (back-edge moves), with the
-- counted tail `add idx; sub cnt, 1; jae head`. The shapes: values shifted through locals (the previous element read after the loop), a swap,
-- a float carry, a table carry (the object of the last iteration in a dead temporary), carries read after the loop ends normally and after a
-- guard exit in the middle, nested loops, and run-time trip counts 0 / 1 / many.

local function shift(t)
  local p2, p1, cur = 0, 0, 0
  for i = 1, #t do
    p2 = p1
    p1 = cur
    cur = t[i]
  end
  return p2, p1, cur
end

local function swap(n)
  local a, b = 1, 2
  for _ = 1, n do
    a, b = b, a
  end
  return a, b
end

local function fcarry(t)
  local last, acc = 0.5, 0.0
  for i = 1, #t do
    acc = acc + last
    last = t[i] * 0.5
  end
  return acc, last
end

local function tcarry(objs)
  local n = 0
  for k = 1, #objs do
    local o = objs[k]
    if o.v then n = n + 1 end
  end
  return n
end

local function mixed(t)
  -- leaves through a guard when an element is not a number
  local prev, s = -1, 0
  for i = 1, #t do
    local x = t[i]
    s = s + x
    prev = x
  end
  return prev, s
end

local function nested(m)
  local last = 0
  for i = 1, #m do
    local row = m[i]
    local p = 0
    for j = 1, #row do
      p, last = last, row[j]
    end
    last = last + p
  end
  return last
end

local nums, objs, rows = {}, {}, {}
for i = 1, 200 do
  nums[i] = i * 3 % 17
  objs[i] = { v = (i % 3 ~= 0) or nil }
end
for i = 1, 30 do
  local r = {}
  for j = 1, (i % 5) do r[j] = i + j end
  rows[i] = r
end

for round = 1, 30 do
  local len = (round * 7) % 23
  local t = {}
  for i = 1, len do t[i] = nums[i] end
  local a, b, c = shift(t)
  local fa, fb = fcarry(t)
  local mt = { 1, 2, 3, 4, 5, 6, 7, 8 }
  if round % 9 == 0 then mt[5] = 2.5 end
  local mp, ms = mixed(mt)
  print(round, len, a, b, c, swap(round), string.format("%.3f %.3f", fa, fb), tcarry(objs), mp, ms, nested(rows))
end
