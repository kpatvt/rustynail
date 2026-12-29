-- Section 124B.1: a lazy-aware side trace whose parent is not lazy-aware (an eager side trace of `map`'s closure tail-calls a loop-free
-- closure natively and leaves at its entry) starts its own region; before, it completed a region nobody had started (the root left by
-- the coroutine of part 6: a frame of another thread; SIGSEGV under GC stress 1). Parts 1 and 6 of s82_pfam.

local function range(a, b) local i = a - 1 return function() i = i + 1 if i <= b then return i end end end
local function map(src, f) return function() local v = src() if v ~= nil then return f(v) end end end
local function filter(src, p)
  return function()
    while true do
      local v = src()
      if v == nil then return nil end
      if p(v) then return v end
    end
  end
end
local function take(src, n) local c = 0 return function() if c >= n then return nil end c = c + 1 return src() end end
local function zip(a, b) return function() local x, y = a(), b() if x ~= nil and y ~= nil then return x * 1000 + y end end end
local function reduce(src, f, acc) for v in src do acc = f(acc, v) end return acc end
local function add(a, b) return a + b end
local function cnt(n) return n + 1 end

-- 1. one head, many pipelines, in phases
for phase = 1, 5 do
  local out = {}
  out[#out + 1] = reduce(map(range(1, 2000), function(x) return x * 2 end), add, 0)
  out[#out + 1] = reduce(filter(range(1, 3000), function(x) return x % 7 == 3 end), add, 0)
  out[#out + 1] = reduce(take(map(range(1, 100000), function(x) return x % 13 end), 1500), add, 0)
  out[#out + 1] = reduce(zip(range(1, 900), map(range(1, 900), function(x) return x % 5 end)), add, 0)
  out[#out + 1] = reduce(map(filter(range(1, 2500), function(x) return x % 3 == 0 end), function(x) return -x end), cnt, 0)
  out[#out + 1] = reduce(map(zip(range(1, 700), range(5, 800)), function(x) return x % 97 end), add, 0)
  -- nested: the iterator's function runs the same head
  out[#out + 1] = reduce(map(range(1, 40), function(i) return reduce(map(range(1, i), function(j) return i * j end), add, 0) end), add, 0)
  print("phase", phase, table.concat(out, " "))
end
-- 6. a yield and an error from inside the iterator
local co = coroutine.wrap(function()
  local s = 0
  for r = 1, 30 do
    s = s + reduce(map(range(1, 100), function(x) if x == 50 then coroutine.yield(x) end return x end), add, 0)
  end
  return s
end)
local ys = 0
while true do
  local v = co()
  if v == 50 then ys = ys + 1 else print("yields", ys, v) break end
end
for r = 1, 30 do
  local ok, err = pcall(reduce, map(range(1, 200), function(x) if x == 77 + r then error("boom " .. x) end return x end), add, 0)
  if r % 10 == 0 then print("error", r, ok, err) end
end
