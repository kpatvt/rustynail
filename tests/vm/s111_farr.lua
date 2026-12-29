-- Section 111A-L (`farr`): float arrays read without their tag bytes. Every loop runs long enough to be traced; the results must be
-- those of the reference whatever the array holds: floats, holes, nils stored later, integers / strings / booleans stored into a
-- float array (by the loop itself, by an alias, by a library function), NaNs, arrays grown, moved, sorted, unpacked.
local out = {}
local function put(...) out[#out + 1] = table.concat({ ... }, " ") end
local function fmt(x)
  if x ~= x then return "nan" end
  if math.type(x) == "float" then return string.format("%.6g", x) end
  return tostring(x)
end

-- 1. plain float rows and a column walk (the matmul shape)
do
  local n = 24
  local m = {}
  for i = 1, n do
    local r = {}
    for j = 1, n do r[j] = (i * j % 7) / n end
    m[i] = r
  end
  local s = 0.0
  for rep = 1, 6 do
    for j = 1, n do
      for k = 1, n do s = s + m[k][j] end
    end
  end
  put("col", fmt(s))
end

-- 2. a hole inside the array part and beyond the last element (capacity above the length)
do
  local t = {}
  for i = 1, 100 do t[i] = i + 0.5 end
  t[40] = nil
  local s, holes = 0.0, 0
  for rep = 1, 4 do
    for i = 1, 128 do
      local v = t[i]
      if v then s = s + v else holes = holes + 1 end
    end
  end
  put("holes", fmt(s), holes)
end

-- 3. an integer stored into a float array in the middle of the loop that reads it
do
  local t = {}
  for i = 1, 200 do t[i] = i * 0.25 end
  local s = 0
  for i = 1, 200 do
    if i == 120 then t[150] = 7 end
    s = s + t[i]
  end
  put("intmid", fmt(s), math.type(t[150]), math.type(s))
end

-- 4. the same through an alias (two names, one table) and through another table that is not the one read
do
  local a = {}
  for i = 1, 150 do a[i] = i / 8 end
  local b = {}
  for i = 1, 150 do b[i] = i / 16 end
  local function run(rd, wr, at)
    local s = 0
    for i = 1, 150 do
      if i == at then wr[i + 5] = i end
      s = s + rd[i]
    end
    return s
  end
  put("alias0", fmt(run(a, b, 1000)))
  put("alias1", fmt(run(a, b, 70)), math.type(b[75]))
  put("alias2", fmt(run(a, a, 70)), math.type(a[75]))
  put("alias3", fmt(run(a, a, 30)), math.type(a[35]))
end

-- 5. strings, booleans, tables stored by the loop
do
  local vals = { "x", true, false, {}, 12 }
  for vi = 1, #vals do
    local t = {}
    for i = 1, 120 do t[i] = i + 0.125 end
    local s, other = 0.0, 0
    for i = 1, 120 do
      if i % 37 == 0 then t[i + 1] = vals[vi] end
      local v = t[i]
      if math.type(v) == "float" then s = s + v else other = other + 1 end
    end
    put("mixed", vi, fmt(s), other)
  end
end

-- 6. nil stored by the loop (the invariant holds: the slot reads as nil afterwards), then a float again
do
  local t = {}
  for i = 1, 160 do t[i] = i * 1.5 end
  local s, nils = 0.0, 0
  for rep = 1, 3 do
    for i = 1, 160 do
      if (i + rep) % 41 == 0 then t[i] = nil end
      local v = t[i]
      if v == nil then nils = nils + 1; t[i] = 0.5 else s = s + v end
    end
  end
  put("nilstore", fmt(s), nils)
end

-- 7. NaN and infinities are floats
do
  local t = {}
  for i = 1, 100 do t[i] = i + 0.0 end
  t[10] = 0 / 0
  t[20] = math.huge
  t[30] = -math.huge
  t[40] = -(0 / 0)
  local nans, s = 0, 0.0
  for rep = 1, 3 do
    for i = 1, 100 do
      local v = t[i]
      if v ~= v then nans = nans + 1 elseif v ~= math.huge and v ~= -math.huge then s = s + v end
    end
  end
  put("nan", nans, fmt(s), math.type(t[10]))
end

-- 8. growth while reading (appends), table.insert / table.remove, table.move, table.sort, table.unpack, table.concat
do
  local t = {}
  local s = 0.0
  for i = 1, 300 do
    t[#t + 1] = i * 0.5
    s = s + t[(i + 1) // 2]
  end
  put("grow", fmt(s), #t)
  for i = 1, 100 do table.insert(t, 1, i + 0.75) end
  for i = 1, 150 do s = s + table.remove(t) end
  put("insrem", fmt(s), #t)
  local u = {}
  for i = 1, 64 do u[i] = i end
  table.move(u, 1, 64, 10, t) -- integers into the float array
  local ints, flts = 0, 0
  for i = 1, #t do
    if math.type(t[i]) == "integer" then ints = ints + 1 else flts = flts + 1 end
  end
  put("move", ints, flts)
  local f = {}
  for i = 1, 200 do f[i] = (i * 7919 % 211) + 0.5 end
  table.sort(f)
  local ok = true
  for i = 2, 200 do if f[i - 1] > f[i] then ok = false end end
  put("sort", tostring(ok), fmt(f[1]), fmt(f[200]))
  local g = { 1.5, 2.5, 3.5, 4.5 }
  local q = 0.0
  for i = 1, 100 do
    local a, b, c, d = table.unpack(g)
    q = q + a + b + c + d
    g[(i % 4) + 1] = q / 1000
  end
  put("unpack", fmt(q))
end

-- 9. constructors: floats, mixed, and a float array that gets an integer through the constructor's own list
do
  local s, k = 0.0, 0
  for i = 1, 200 do
    local t = { i + 0.5, i * 2.0, 0.25 }
    local u = { i + 0.5, i, "s" }
    s = s + t[1] + t[2] + t[3] + u[1]
    if math.type(u[2]) == "integer" then k = k + u[2] end
  end
  put("ctor", fmt(s), k)
end

-- 10. integer keys beyond the array part and a float array with a metatable (`__index` answers the holes)
do
  local t = setmetatable({}, { __index = function(_, i) return -i end })
  for i = 1, 90 do t[i] = i + 0.5 end
  t[45] = nil
  local s = 0
  for rep = 1, 3 do
    for i = 1, 100 do s = s + t[i] end
  end
  put("meta", fmt(s))
end

-- 11. rawset / rawget, numeric for with a float step over a float array, ipairs and pairs
do
  local t = {}
  for i = 1, 128 do t[i] = i / 4 end
  local s = 0
  for i = 1, 128 do
    if i == 64 then rawset(t, 100, 3) end
    s = s + rawget(t, i)
  end
  local p, q = 0, 0
  for rep = 1, 2 do
    for _, v in ipairs(t) do p = p + v end
    for _, v in pairs(t) do q = q + v end
  end
  put("raw", fmt(s), fmt(p), fmt(q), math.type(s))
end

-- 12. two-dimensional: rows that are float arrays except some (an integer row, a row with a hole, a row with a string)
do
  local n = 40
  local m = {}
  for i = 1, n do
    local r = {}
    for j = 1, n do r[j] = (i + j) / 3 end
    m[i] = r
  end
  for j = 1, n do m[7][j] = j end
  m[11][5] = nil
  m[13][5] = "9"
  local s, bad = 0, 0
  for rep = 1, 4 do
    for j = 1, n do
      for k = 1, n do
        local v = m[k][j]
        if v == nil then bad = bad + 1 elseif type(v) == "string" then bad = bad + 100 else s = s + v end
      end
    end
  end
  put("rows", fmt(s), bad)
end

-- 13. a collection between the stores and the reads (weak values cleared from an array part)
do
  local w = setmetatable({}, { __mode = "v" })
  for i = 1, 64 do w[i] = i + 0.5 end
  w[10] = {}
  w[20] = {}
  collectgarbage()
  local s, nils = 0.0, 0
  for rep = 1, 3 do
    for i = 1, 64 do
      local v = w[i]
      if v == nil then nils = nils + 1 else s = s + v end
    end
  end
  put("weak", fmt(s), nils)
end

-- 14. the store of an integer and the read of the float array are one loop; the two tables are different ones while the loop is
-- recorded and the same one later (the read then sees the integers the loop stored)
do
  local function run(rd, wr, n)
    local s = 0
    for i = 2, n do
      s = s + rd[i - 1]
      wr[i] = i
    end
    return s
  end
  local function mk(n)
    local t = {}
    for i = 1, n do t[i] = i + 0.5 end
    return t
  end
  local r = 0
  for c = 1, 6 do r = r + run(mk(120), mk(120), 120) end
  put("same0", fmt(r))
  local x = mk(120)
  local v = run(x, x, 120)
  put("same1", fmt(v), math.type(x[60]), math.type(v))
  local y = mk(120)
  put("same2", fmt(run(y, mk(120), 120) + run(y, y, 120)))
  -- (the written table comes from an array: another table for the first 89 iterations, then the table that is read: the loop is one
  -- path, and the float-array bit of the read table is cleared while the trace runs)
  local function run2(rd, W, n)
    local s = 0.0
    for i = 2, n do
      s = s + rd[i - 1]
      W[i][i] = i
    end
    return s
  end
  for c = 1, 3 do
    local rd, other, W = mk(150), mk(150), {}
    for i = 1, 150 do W[i] = (i < 90) and other or rd end
    put("same3", c, fmt(run2(rd, W, 150)), math.type(rd[100]), math.type(rd[50]))
  end
end

-- 15. a helper stores an integer into the array part (a rehash moves the key in) between two reads; again two tables first, one later
do
  local function run(t, u, k, i)
    local a = t[1]
    u[3] = i
    local b = t[k]
    return a + (b or 0)
  end
  -- (the tables and the index come from arrays, so the loop has one path whether the two tables are different or the same)
  local T, U, K = {}, {}, {}
  for i = 1, 400 do
    T[i] = { 1.5, 2.5 }
    if i <= 300 then U[i] = { 3.5, 4.5 }; K[i] = 2 else U[i] = T[i]; K[i] = 3 end
  end
  local s = 0
  for i = 1, 400 do
    s = s + run(T[i], U[i], K[i], i)
  end
  put("help", fmt(s), math.type(s))
end

-- 16. a nil stored by the loop is read back later as nil (not as a number): the read is two slots behind the store
do
  local t = {}
  for i = 1, 200 do t[i] = i * 2.5 end
  local s, nils = 0.0, 0
  for i = 3, 200 do
    local v = t[i - 2]
    if v == nil then nils = nils + 1 else s = s + v end
    if i % 5 == 0 then t[i] = nil else t[i] = i + 0.25 end
  end
  put("nilread", fmt(s), nils)
end

-- 17. (section 117) a float-array guard does not hold behind a helper that stores a non-number into the array: the read after the append
-- must check the table again (MUTANT `farr_chk_stale`)
do
  local s, n = 0.0, 0
  local box = {}
  for i = 1, 300 do
    local t = { i + 0.5, i + 1.5, i + 2.5, i + 3.5 }
    local a = t[1]
    if i % 3 == 0 then t[#t + 1] = box else t[#t + 1] = "x" end
    local b = t[2]
    s = s + a + b
    n = n + #t
  end
  put("stale", fmt(s), n)
end
do
  local t = {}
  for i = 1, 64 do t[i] = i + 0.125 end
  local s = 0.0
  for i = 1, 300 do
    local a = t[1 + i % 8]
    rawset(t, 65 + i, i % 2 == 0 and "y" or 1.5)
    s = s + a + t[2 + i % 8]
  end
  put("stale2", fmt(s), #t)
end

do
  -- `table.move` copies a value the trace never typed into a float array: a string ends the invariant behind the guard of `t[3]`
  local src = {}
  for j = 1, 8 do src[j] = j + 0.5 end
  local P = {}
  for j = 1, 300 do
    local t = {}
    for k = 1, 8 do t[k] = k + 0.25 end
    P[j] = t
  end
  local cnt, s = 0, 0.0
  for i = 1, 300 do
    local t = P[i]
    local a = t[3]
    if i == 200 then src[1] = "z" end
    table.move(src, 1, 1, 1, t)
    local v = t[1]
    if type(v) == "string" then cnt = cnt + 1 else s = s + v end
    s = s + a
  end
  put("stale3", fmt(s), cnt)
end

for i = 1, #out do print(out[i]) end
