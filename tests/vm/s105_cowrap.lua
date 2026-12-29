-- Section 105.4 (`t1cowrap`): `coroutine.wrap` functions and other native closures called from compiled loops with every wanted-result
-- count, arguments passed in, errors raised inside and after the end, a dead coroutine, call sites that see both kinds of closure.

local function gen(n)
  return coroutine.wrap(function(...)
    local a = ...
    for i = 1, n do a = coroutine.yield(i, i * 2, a) end
    return "done", n
  end)
end

local g = gen(1 << 40)
local s = 0
for i = 1, 3000 do
  g()                               -- no result wanted
  local x = g(i)                    -- one
  local a, b = g(i)                 -- two
  local p, q, r, t = g(i)           -- four: the fourth is nil
  local tt = { g(i) }               -- all of them
  s = s + x + a + b + p + q + r + (t == nil and 1 or 0) + #tt + tt[3]
end
print("results", s)

-- the coroutine finishes, then is resumed again (error: dead coroutine)
local short = gen(5)
local seen = {}
for i = 1, 8 do
  local ok, v, w = pcall(short, i)
  seen[#seen + 1] = tostring(ok) .. ":" .. tostring(v) .. ":" .. tostring(w)
end
print("short", table.concat(seen, " "))

-- an error raised inside the coroutine propagates through the wrap call (with position information)
local boom = coroutine.wrap(function()
  for i = 1, 200 do coroutine.yield(i) end
  error("boom")
end)
local n, msg = 0, nil
for _ = 1, 300 do
  local ok, v = pcall(boom)
  if ok then n = n + v else msg = v; break end
end
print("boom", n, (msg:gsub("^.-:%d+: ", "")))

-- an error object that is not a string
local tbl = coroutine.wrap(function() coroutine.yield(1) error({ code = 7 }) end)
tbl()
local ok, e = pcall(tbl)
print("table error", ok, type(e), e.code)

-- one call site, several kinds of callee: wrap functions, a native closure that is not one (gmatch), a light native, a Lua closure
local words = "alpha beta gamma delta epsilon zeta eta theta iota kappa"
local acc = {}
for r = 1, 400 do
  local fs = {
    coroutine.wrap(function() local k = 0 while true do k = k + 1 coroutine.yield("w" .. k) end end),
    string.gmatch(words, "%a+"),
    function() return "lua" end,
    tostring,
  }
  for j = 1, #fs do
    local v = fs[j](r)
    if r % 97 == 0 then acc[#acc + 1] = v end
  end
end
print("mixed", table.concat(acc, ","))

-- wrap inside wrap (a resumed coroutine calls another wrap function)
local inner = gen(1 << 40)
local outer = coroutine.wrap(function()
  while true do
    local a, b = inner(1)
    coroutine.yield(a + b)
  end
end)
local z = 0
for _ = 1, 2000 do z = z + outer() end
print("nested", z)
