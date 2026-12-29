-- Section 116.4 (`farr` on by default): a table becomes a float array when its array part grows from at least 4 slots that all hold
-- floats (or nothing). The cases below change what an array holds around that moment, and between a trace's clear of the bit and its
-- later stores: helper calls that grow a table (and may grant the bit) inside loops that also store non-floats into it.
local out = {}
local function put(...) out[#out + 1] = table.concat({ ... }, " ") end
local function fmt(x)
  if x ~= x then return "nan" end
  if math.type(x) == "float" then return string.format("%.6g", x) end
  return tostring(x)
end
local function sum(t, n)
  local s = 0
  for i = 1, n do
    local v = t[i]
    if v then s = s + v end
  end
  return s
end

-- 1. an array that becomes a float array only after its growth, then gets an integer, then floats again and grows again
do
  local acc = 0
  for rep = 1, 60 do
    local t = {}
    for i = 1, 3 do t[i] = i + 0.5 end -- (3 slots: below the threshold)
    acc = acc + sum(t, 3)
    for i = 4, 20 do t[i] = i * 0.25 end -- grown past 4 slots: granted
    acc = acc + sum(t, 20)
    t[2] = rep -- an integer: the bit ends
    acc = acc + sum(t, 20)
    t[2] = 0.5 -- floats only again, but the bit is not given back until the next growth
    for i = 21, 40 do t[i] = i / 3 end -- grows: granted again
    acc = acc + sum(t, 40)
  end
  put("regrant", fmt(acc))
end

-- 2. inside one loop: an integer stored, overwritten by a float, the table grown by an append (a helper that may grant the bit),
--    then an integer stored again; another loop reads it as floats (a missed clear would read the integer's payload as a float)
do
  local t = {}
  for i = 1, 8 do t[i] = i + 0.125 end
  local seen = 0
  for i = 1, 300 do
    t[1] = i -- integer
    t[1] = i + 0.5 -- float again
    t[#t + 1] = i * 0.5 -- append: growth
    t[1] = i * 3 -- integer again
    local s = 0
    for k = 1, 8 do s = s + t[k] end
    seen = seen + s
    if #t > 64 then
      for k = #t, 9, -1 do t[k] = nil end
    end
  end
  put("race", fmt(seen), math.type(t[1]), #t)
end

-- 2b. a fresh array per round, so that the append grows it (8 -> 16 slots: the growth looks at the values) in every round: the integer
--     stored after the append needs its own clear of the bit; the reading loop records slot 1 as a float
do
  local seen, ints = 0, 0
  for i = 1, 400 do
    local t = { 0.5, 1.5, 2.5, 3.5, 4.5, 5.5, 6.5, 7.5 }
    t[2] = i -- integer
    t[2] = i + 0.25 -- float again
    t[#t + 1] = i * 0.5 -- append: the array part grows
    t[2] = i * 3 -- integer again
    local s = 0
    for k = 1, 9 do s = s + t[k] end
    seen = seen + s
    if math.type(t[2]) == "integer" then ints = ints + 1 end
  end
  put("race2", fmt(seen), ints)
end

-- 2c. a float load from a float array does not prove anything about the bit: the integer store behind it must clear it
do
  local seen = 0
  for i = 1, 400 do
    local t = { 0.5, 1.5, 2.5, 3.5, 4.5, 5.5, 6.5, 7.5 }
    t[#t + 1] = 8.5 -- grown: a float array
    local v = t[1] -- a float load
    t[3] = i -- an integer store
    local s = v
    for k = 1, 9 do s = s + t[k] end
    seen = seen + s
  end
  put("loadf", fmt(seen))
end

-- 2d. an array that holds an integer when it grows is no float array; a loop that recorded its first slot as a float reads the integer
do
  local seen = 0
  for i = 1, 400 do
    local t = { 0.5, 1.5, 2.5, 3.5 }
    t[2] = i -- an integer among floats
    for k = 5, 12 do t[k] = k + 0.5 end -- grows from 4 slots
    local s = 0
    for k = 1, 12 do s = s + t[k] end
    seen = seen + s
  end
  put("noscan", fmt(seen))
end

-- 2e. rounds of one traced loop that builds a table (its growths make it a float array), changes it, and hands it to a reader whose
--     loop is recorded on such a table: the reader's float loads trust the bit, so every non-float the round stores must have cleared it
local function reader(t, n)
  local s = 0
  for k = 1, n do s = s + t[k] end
  return s
end
do
  local r1, r2, r3, r4 = 0, 0, 0, 0
  for round = 1, 600 do
    -- a float load does not prove anything about the bit: the integer store behind it clears it
    local u = {}
    for k = 1, 16 do u[k] = k * 0.5 end
    local v = u[2]
    u[5] = round
    r1 = r1 + reader(u, 16) + v
    -- integer, float, append (the growth 16 -> 32 slots looks at the values: all floats), integer again
    local w = {}
    for k = 1, 16 do w[k] = k * 0.25 end
    w[4] = round
    w[4] = 0.5
    w[#w + 1] = round + 0.5
    w[4] = round * 2
    r2 = r2 + reader(w, 17)
    -- grown with an integer in it: no float array
    local t = { 0.5, 1.5, 2.5, 3.5 }
    t[2] = round
    for k = 5, 12 do t[k] = k + 0.5 end
    r3 = r3 + reader(t, 12)
    -- a plain float array for comparison, then a string in it
    local f = {}
    for k = 1, 12 do f[k] = k / 4 end
    r4 = r4 + reader(f, 12)
    f[7] = "s"
    r4 = r4 + #f
  end
  put("rounds", fmt(r1), fmt(r2), fmt(r3), fmt(r4))
end

-- 3. the same with table.insert as the growing helper and a string stored
do
  local t = {}
  for i = 1, 6 do t[i] = i * 1.5 end
  local cnt, s = 0, 0.0
  for i = 1, 200 do
    t[3] = "x"
    t[3] = 2.5
    table.insert(t, i + 0.25)
    t[3] = (i % 2 == 0) and "y" or 4.5
    for k = 1, 6 do
      local v = t[k]
      if type(v) == "number" then s = s + v else cnt = cnt + 1 end
    end
    if #t > 40 then
      for k = #t, 7, -1 do table.remove(t) end
    end
  end
  put("insert", fmt(s), cnt, tostring(t[3]))
end

-- 4. small float arrays that never reach the threshold, and arrays built by constructors, read by a hot loop
do
  local rows = {}
  for i = 1, 50 do rows[i] = { i * 0.5, i * 0.25, i * 0.125 } end
  local big = { 1.5, 2.5, 3.5, 4.5, 5.5, 6.5, 7.5, 8.5, 9.5 }
  local s = 0.0
  for rep = 1, 40 do
    for i = 1, 50 do
      local r = rows[i]
      s = s + r[1] + r[2] + r[3]
    end
    for k = 1, 9 do s = s + big[k] end
  end
  big[5] = true
  local c = 0
  for k = 1, 9 do if type(big[k]) == "number" then c = c + 1 end end
  put("small", fmt(s), c)
end

-- 5. a column walk over rows of which some get an integer later (the guard of the float-array bit fails for them)
do
  local n = 16
  local m = {}
  for i = 1, n do
    local r = {}
    for j = 1, n do r[j] = (i + j) / n end
    m[i] = r
  end
  local s = 0.0
  for rep = 1, 30 do
    if rep == 10 then m[5][3] = 7 end
    if rep == 20 then m[9][1] = 2 end
    for j = 1, n do
      for k = 1, n do s = s + m[k][j] end
    end
  end
  put("colmix", fmt(s), math.type(m[5][3]))
end

-- 6. nil holes and NaNs around a growth, table.move into and out of a float array, weak values
do
  local t = {}
  for i = 1, 10 do t[i] = i * 0.75 end
  t[4] = nil
  for i = 11, 30 do t[i] = i * 0.75 end
  t[12] = 0 / 0
  local s, nans = 0.0, 0
  for rep = 1, 30 do
    for i = 1, 30 do
      local v = t[i]
      if v == nil then
      elseif v ~= v then nans = nans + 1
      else s = s + v end
    end
  end
  local u = table.move(t, 1, 10, 1, {})
  table.move({ 1, 2, 3 }, 1, 3, 20, t)
  local w = setmetatable({}, { __mode = "v" })
  for i = 1, 12 do w[i] = i + 0.5 end
  local ws = 0
  for rep = 1, 20 do for i = 1, 12 do ws = ws + (w[i] or 0) end end
  put("holes", fmt(s), nans, fmt(sum(u, 10)), math.type(t[20]), fmt(sum(t, 30) ~= sum(t, 30) and 0 or 1), fmt(ws))
end

print(table.concat(out, "\n"))
