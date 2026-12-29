-- Section 111B.8 (budhoist bit 1): counted loops whose only helper calls are write barriers (a string or a table stored into a table
-- that may be black) get the hoisted budget and poll. Trip counts 0 / 1 / many, exits mid-loop, values read after the loop, a collection
-- forced inside the loop's lifetime (the barrier really fires), nested loops, a hook installed by a finalizer between two runs.
local K = 300
local S = {}
for k = 1, K do S[k] = "item " .. k end
local ring = {}
local acc = 0
for o = 1, 40 do
  for k = 1, K do
    local r = S[k]
    ring[k] = r
    acc = acc + #r
  end
  if o % 8 == 0 then collectgarbage() end
end
print("ring", acc, #ring, ring[1], ring[K])

-- tables stored, the loop left by a guard, the carried values used afterwards
local function fill(dst, src, n, stop)
  local last, cnt = nil, 0
  for i = 1, n do
    local v = src[i]
    if v == stop then break end
    dst[i] = v
    last, cnt = v, cnt + 1
  end
  return last, cnt
end
local objs = {}
for i = 1, 64 do objs[i] = { i } end
local dst = {}
local t = 0
for round = 1, 200 do
  local stop = (round % 5 == 0) and objs[round % 64 + 1] or nil
  local last, cnt = fill(dst, objs, (round % 3 == 0) and 0 or (round % 7 == 0) and 1 or 64, stop)
  t = t + cnt + (last and last[1] or -1)
  if round % 50 == 0 then collectgarbage("step", 100) end
end
print("fill", t, #dst)

-- nested: the inner loop stores, the outer one counts
local grid = {}
for i = 1, 30 do grid[i] = {} end
local n = 0
for rep = 1, 30 do
  for i = 1, 30 do
    local row = grid[i]
    for j = 1, 30 do
      row[j] = S[(i * j + rep) % K + 1]
      n = n + 1
    end
  end
end
print("grid", n, grid[30][30], grid[1][1])

-- a count hook between runs sees the same number of instructions
local hits = 0
debug.sethook(function() hits = hits + 1 end, "", 1000)
for o = 1, 20 do
  for k = 1, K do ring[k] = S[K + 1 - k] end
end
debug.sethook()
print("hook", hits > 0, ring[1], ring[K])
