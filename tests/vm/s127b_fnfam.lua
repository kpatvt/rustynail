-- section 127B.1 (`pfam` bit 6): function-entry families. One `filter` closure prototype serves several predicate / source prototypes
-- (each pipeline instance gets its own root), nested filters alternate two closures of one prototype (the dispatch cache's second entry),
-- a recursive local function with a loop (no family), an upvalue replaced by `debug.setupvalue` while the pipeline runs, an error raised
-- inside a predicate, and a coroutine-driven source.

local function range(a, b)
  local i = a - 1
  return function()
    i = i + 1
    if i <= b then return i end
  end
end

local function records(n)
  local i = 0
  return function()
    if i >= n then return nil end
    i = i + 1
    return { id = i, kind = i % 4, value = (i * 37) % 101 }
  end
end

local function filter(pred, src)
  return function()
    while true do
      local v = src()
      if v == nil then return nil end
      if pred(v) then return v end
    end
  end
end

local function map(f, src)
  return function()
    local v = src()
    if v ~= nil then return f(v) end
  end
end

local function count(src)
  local n = 0
  for _ in src do n = n + 1 end
  return n
end

local function sum(src)
  local s = 0
  for v in src do s = s + v end
  return s
end

-- 1. one filter prototype, several predicate prototypes and sources
for round = 1, 3 do
  local out = {}
  for k = 0, 3 do
    out[#out + 1] = count(filter(function(r) return r.kind == k end, records(400)))
  end
  out[#out + 1] = sum(filter(function(x) return x % 3 == 0 end, range(1, 600)))
  out[#out + 1] = sum(map(function(r) return r.value end, filter(function(r) return r.value > 50 end, records(500))))
  out[#out + 1] = count(filter(function(x) return x % 7 == 1 end, map(function(x) return x * x end, range(1, 700))))
  print("round", round, table.concat(out, " "))
end

-- 2. nested filters: two closures of the filter prototype alternate at every element
local nested = filter(function(x) return x % 2 == 0 end, filter(function(x) return x % 3 ~= 0 end, range(1, 3000)))
print("nested", sum(nested))
local deep = filter(function(r) return r.kind ~= 1 end,
  filter(function(r) return r.value % 2 == 1 end, filter(function(r) return r.id % 5 ~= 0 end, records(2000))))
print("deep", count(deep))

-- 3. a recursive local function with a loop: it reads itself from an upvalue (no family)
local function walk(t, depth)
  local s = 0
  for i = 1, #t do
    local v = t[i]
    if type(v) == "table" then s = s + walk(v, depth + 1) else s = s + v * depth end
  end
  return s
end
local tree = {}
for i = 1, 30 do tree[i] = { i, { i + 1, i + 2, { i * 2 } }, i % 3 } end
local wsum = 0
for _ = 1, 40 do wsum = wsum + walk(tree, 1) end
print("walk", wsum)

-- 4. the predicate upvalue replaced while the pipeline runs (the closure's key changes under its root)
local function odd(x) return x % 2 == 1 end
local function big(x) return x > 900 end
local swp = filter(odd, range(1, 2000))
local seen, total = 0, 0
for v in swp do
  seen = seen + 1
  total = total + v
  if seen == 300 then
    local idx = 1
    while debug.getupvalue(swp, idx) ~= "pred" do idx = idx + 1 end
    debug.setupvalue(swp, idx, big)
  end
end
print("swap", seen, total)

-- 5. an error inside a predicate, caught; the pipeline is used again afterwards
local function picky(limit)
  return function(r)
    if r.id == limit then error("limit " .. limit) end
    return r.kind == 2
  end
end
for _, limit in ipairs({ 150, 350, 10000 }) do
  local ok, res = pcall(count, filter(picky(limit), records(600)))
  print("picky", limit, ok, ok and res or res:match("limit %d+"))
end

-- 6. a coroutine as the source of a filter
local co_src = coroutine.wrap(function()
  for i = 1, 1500 do coroutine.yield(i) end
end)
print("co", sum(filter(function(x) return x % 5 == 0 end, co_src)))

-- 7. a function with a loop whose upvalue callee is a C function (no family)
local insert = table.insert
local function fill(t, n)
  for i = 1, n do insert(t, i * 2) end
  return t
end
local filled = 0
for _ = 1, 60 do filled = filled + #fill({}, 50) end
print("fill", filled)

-- 8. section 127B.2 (`closrec`): closures made on a hot path: two captured registers right before the RETURN, none, a float and a closure
-- captured, a captured local changed after the closure is made (not recordable as a closed upvalue: the interpreter's open upvalue sees it)
local function from_list(t)
  local i = 0
  return function()
    i = i + 1
    return t[i]
  end
end
local function getter() return function(r) return r.v end end
local function scaler(x, f)
  return function(y) return f(x * y) end
end
local function late()
  local n = 0
  local f = function() n = n + 1; return n end
  n = 10
  return f
end
local function flr(z) return z // 1 end
local acc, accf, accl = 0, 0.0, 0
for k = 1, 3000 do
  local it = from_list({ k, k + 1, k + 2 })
  local g = getter()
  acc = acc + it() + it() + it() + g({ v = k })
  local s = scaler(k + 0.5, flr)
  accf = accf + s(2)
  accl = accl + late()()
end
print("closures", acc, accf, accl)
