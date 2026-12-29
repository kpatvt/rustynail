-- table.concat: array-part fast path (181AP) against the reference: dense, holed, hash-part, __index, numbers, errors, ranges, separators.
local function show(...) print(...) end
local function try(f, ...)
  local ok, r = pcall(f, ...)
  show(ok, r)
end
local C = table.concat

-- dense string arrays, all separators, ranges
local t = {}
for i = 1, 20 do t[i] = "s" .. i end
show(C(t), C(t, ""), C(t, ","), C(t, ", ", 3, 7), C(t, "-", 20, 20), C(t, "-", 21, 20), C(t, "ab", 5, 4))
show(C(t, ",", 1, 20), C(t, ",", 19), C({}), C({}, ","), C({}, ",", 1, 0))
-- numbers (integers, floats, negative zero, huge) mixed with strings
local n = { 1, 2.5, "x", -0.0, 1e100, math.maxinteger, math.mininteger, 3.0, "", 0.1, 0.375 }
show(C(n, "|"), C(n), C(n, "", 2, 5))
-- strings with embedded zeros and long strings
local z = { "a\0b", string.rep("q", 300), "", "\255" }
show(#C(z), C(z, "\0"):byte(1, -1))
-- invalid values at various indices
for _, bad in ipairs({ {}, true, print, io.stdout, coroutine.create(print) }) do
  local b = { "a", "b", bad, "d" }
  try(C, b, ",")
  try(C, b, ",", 1, 2)
  try(C, b, ",", 4, 4)
end
try(C, { "a", nil, "c" }, ",", 1, 3)
try(C, { "a", "b" }, ",", 1, 3)
try(C, { "a", "b" }, ",", 0, 1)
try(C, { "a", "b" }, ",", -1, 1)
try(C, { n = 1 }, ",", 1, 1)
-- hash-part elements (array too small / elements assigned out of order)
local h = {}
h[3] = "c"; h[1] = "a"; h[2] = "b"; h[5] = "e"; h[4] = "d"
show(C(h, ","), #h)
local h2 = { "x", "y" }
h2[10] = "j"; h2[3] = "z"
show(C(h2, ",", 1, 3), C(h2, ",", 10, 10))
try(C, h2, ",", 1, 4)
-- integer-valued float keys come back as ints
local fk = {}
fk[1.0] = "one"; fk[2.0] = "two"
show(C(fk, "+"))
-- __index supplies the missing elements
local base = { "p", "q", "r" }
local proxy = setmetatable({}, { __index = function(_, k) return "v" .. k end, __len = function() return 4 end })
show(C(proxy, ","), C(proxy, ",", 2, 3))
local mt = setmetatable({ "own1" }, { __index = base })
show(C(mt, ",", 1, 3))
local mt2 = setmetatable({ "a", "b", "c" }, { __index = function() return "dflt" end })
mt2[2] = nil
show(C(mt2, ",", 1, 3))
local bad = setmetatable({ "a" }, { __index = function() return {} end })
try(C, bad, ",", 1, 2)
-- __index that errors / that modifies the table while concatenating
local tm = setmetatable({ "a", "b" }, { __index = function(t, k) error("idx " .. k, 0) end })
try(C, tm, ",", 1, 3)
local grow = { "a", "b" }
setmetatable(grow, { __index = function(t, k) rawset(t, k, "g" .. k); for i = 1, 100 do rawset(t, 100 + i, "x") end return "m" .. k end })
show(C(grow, ",", 1, 5), #grow >= 2)
-- argument errors
try(C, nil)
try(C, { "a" }, {})
try(C, { "a" }, ",", "x")
try(C, { "a" }, 1)
try(C, { "a", "b" }, 5, 1, 2)
show(C({ "a", "b" }, 5, 1, 2))
show(C({ "a", "b", "c" }, ",", "2", "3"))
try(C, { "a", "b", "c" }, ",", 1.5)
-- wide index ranges that do not overflow
show(C({}, ",", math.maxinteger, math.maxinteger - 1))
try(C, {}, ",", math.maxinteger, math.maxinteger)
try(C, {}, ",", math.mininteger, math.mininteger)
-- after table growth / shrink, with removals
local g = {}
for i = 1, 100 do g[i] = tostring(i) end
for i = 100, 51, -1 do g[i] = nil end
show(#C(g, ","), C(g, ",", 48, 52 > #g and #g or 52))
for i = 1, 5 do g[#g + 1] = "n" .. i end
show(C(g, ",", 49, 55))
-- table.concat is hot: many calls, results hashed
local hsum = 0
local arr = {}
for i = 1, 30 do arr[i] = (i % 3 == 0) and i or ("k" .. i) end
for r = 1, 2000 do
  arr[(r % 30) + 1] = (r % 2 == 0) and r or ("w" .. r)
  local s = C(arr, r % 5 == 0 and "" or ";", 1, 30 - r % 7)
  hsum = (hsum * 31 + #s + s:byte(r % #s + 1)) % 1000003
end
show("hot", hsum)
-- GC pressure: result strings and sources collected while concatenating
local live = {}
for r = 1, 300 do
  local p = {}
  for i = 1, 40 do p[i] = string.rep("z", i) .. r end
  live[r % 7 + 1] = C(p, "/")
  if r % 50 == 0 then collectgarbage() end
end
show(#live[1], #live[7])
