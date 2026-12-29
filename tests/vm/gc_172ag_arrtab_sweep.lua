-- 172AG: array-only constructors ({l, r}) and the young sweep's batched free of dead tables.
-- Output is compared with the reference interpreter: only observable semantics (order, finalizers, weak tables, counts' monotonicity).

-- array constructors: contents, length, pairs order, growth after construction
local function mk(n)
  if n == 1 then return {1} end
  if n == 2 then return {1, 2} end
  if n == 3 then return {1, 2, 3} end
  if n == 5 then return {1, 2, 3, 4, 5} end
  return {1, 2, 3, 4, 5, 6, 7, 8, 9}
end
for _, n in ipairs{1, 2, 3, 5, 9} do
  local t = mk(n)
  local o = {}
  for k, v in pairs(t) do o[#o + 1] = k .. "=" .. v end
  print(n, #t, table.concat(o, ","))
  t[n + 1] = "x"; t.k = "y"; t[n + 3] = "z"
  local o2 = {}
  for k, v in pairs(t) do o2[#o2 + 1] = tostring(k) .. "=" .. tostring(v) end
  print(#o2, table.concat(o2, ","))
end
local function pair(a, b) return {a, b} end
local p = pair(nil, 2)
print(p[1], p[2], #p == 2 or #p == 0)
p = pair(1, nil); print(p[1], p[2])

-- build a lot of dead tables of every shape with live ones interleaved, finalizers and weak tables
collectgarbage("stop")
local fin = 0
local gcmt = {__gc = function() fin = fin + 1 end}
local weak = setmetatable({}, {__mode = "v"})
local keep, nkeep = {}, 0
local made = 0
for i = 1, 3000 do
  local t
  local m = i % 6
  if m == 0 then t = {i, i + 1}
  elseif m == 1 then t = {x = i}
  elseif m == 2 then t = {i, x = i}
  elseif m == 3 then t = setmetatable({i}, gcmt); made = made + 1
  elseif m == 4 then t = {}
  else t = {i, i, i, i, i} end
  if i % 11 == 0 then nkeep = nkeep + 1; keep[nkeep] = t end
  if i % 7 == 0 then weak[#weak + 1] = t end
end
collectgarbage("restart")
local before = collectgarbage("count")
collectgarbage()
collectgarbage()
local after = collectgarbage("count")
print("count dropped", after < before)
local alive = 0
for _ = 1, #weak do alive = alive + 1 end
local wl = 0
for k, v in pairs(weak) do wl = wl + 1 end
print("kept", nkeep, "weak survivors <= weak made", wl <= 3000 // 7)
print("finalizers ran", fin <= made, fin > 0)

-- the count never goes up across a full collection that frees garbage (sweeps are atomic for the program)
for r = 1, 5 do
  for i = 1, 2000 do local _ = {i, i} end
  local c0 = collectgarbage("count")
  collectgarbage("collect")
  local c1 = collectgarbage("count")
  print("round", r, c1 <= c0)
end

-- incremental steps and young collections around array tables
collectgarbage("generational")
local live = {}
for i = 1, 5000 do
  local t = {i, i * 2}
  if i % 5 == 0 then live[#live + 1] = t end
end
collectgarbage("step", 0)
local s = 0
for _, t in ipairs(live) do s = s + t[1] + t[2] end
print("live sum", #live, s)
collectgarbage("incremental")
for i = 1, 5000 do local _ = {i, i * 2} end
collectgarbage()
print("done")
