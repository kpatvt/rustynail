-- 5.4 `alimit` under compiled code: `#t` of a table with holes depends on the array limit, which every integer access past it
-- moves (`ipairs` loops that end inside the array, appends `t[#t + 1] = v`, reads, stores, `#t` itself). The generator is a
-- private LCG, so the reference interpreter runs the same operations. Printed: a running checksum of every `#t` seen.
local a1, a2 = ...
local seed = tonumber(a1) or 12345
local function rnd(n)
  seed = (seed * 1103515245 + 12345) % 2147483648
  return (seed >> 8) % n
end
local ck = 0
local function mix(x) ck = (ck * 31 + x + 7) % 1000000007 end

local function mk()
  local kind, n, t = rnd(4), rnd(20) + 1, nil
  if rnd(8) == 0 then n = n + 30 end
  if kind == 0 then
    t = {1, 2, 3, 4, 5, 6, 7, 8}
    n = 8
  elseif kind == 1 then
    t = {1, 2, 3, 4, 5, 6}
    for i = 7, n do t[i] = i end
    if n < 6 then n = 6 end
  else
    t = {}
    for i = 1, n do t[i] = i end
  end
  for i = n, rnd(n) + 1, -1 do t[i] = nil end
  if rnd(2) == 0 then mix(#t) end
  return t
end

local function sum_ipairs(t)
  local s = 0
  for i, v in ipairs(t) do s = s + i * 3 + v end
  return s
end
local function sum_ipairs_nest(ts)
  local s = 0
  for j = 1, #ts do
    local t = ts[j]
    for _, v in ipairs(t) do s = s + v end
    mix(#t)
  end
  return s
end
local function sum_pairs(t)
  local s = 0
  for k, v in pairs(t) do s = s + k + v end
  return s
end
local function append(t, v) t[#t + 1] = v end
local function fill(t, k)
  for i = 1, k do t[#t + 1] = i end
end
local function probe(t, i)
  local a = t[i]
  local b = #t
  t[i] = a
  return b
end
local function lens(t, k)
  local s = 0
  for i = 1, k do
    s = s + #t
    if i % 5 == 0 then t[#t + 1] = i elseif i % 7 == 0 then t[#t] = nil end
  end
  return s
end

local ts = {}
for i = 1, 6 do ts[i] = mk() end
local rounds = tonumber(a2) or 3000
for r = 1, rounds do
  local j = rnd(6) + 1
  local t = ts[j]
  local op = rnd(12)
  if op == 0 then
    mix(sum_ipairs(t))
  elseif op == 1 then
    mix(sum_ipairs_nest(ts))
  elseif op == 2 then
    mix(sum_pairs(t))
  elseif op == 3 then
    append(t, r)
  elseif op == 4 then
    fill(t, rnd(12))
  elseif op == 5 then
    mix(probe(t, rnd(40) + 1))
  elseif op == 6 then
    t[rnd(20) + 1] = nil
  elseif op == 7 then
    t[rnd(20) + 1] = r
  elseif op == 8 then
    mix(lens(t, rnd(20)))
  elseif op == 9 then
    ts[j] = mk()
  elseif op == 10 then
    local n = #t
    for i = n, n - rnd(4), -1 do
      if i >= 1 then t[i] = nil end
    end
  else
    mix(t[rnd(40) + 1] or 0)
  end
  mix(#ts[j])
  if #ts[j] > 80 then ts[j] = mk() end
  if r % 500 == 0 then print(r, ck) end
end
print("done", ck)
