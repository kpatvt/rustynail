-- 215BX: the growth step of an append `t[asize + 1] = v` (rn-core `grow_append`, and the one-node shortcut of `rehash_append`) must give the
-- reference's decision: new array size, hash part, border, traversal order and the exact bytes `collectgarbage('count')` accounts.
-- Shapes: no hash part / a one-node hash part (key 0, a negative, a huge, a float, a string, a boolean; a dead node) / two nodes, then appends
-- to a full array part; holes; integer keys of the hash part inside the array range; appends past `asize + 1`; table.insert; random op
-- sequences. The collector is stopped while building; the outputs are compared with the reference Lua.
collectgarbage("stop")
local function bytes() if _VERSION == "Lua 5.4" then return 0 end return math.floor(collectgarbage("count") * 1024 + 0.5) end

local function keys_of(t)
  local parts, hasstr = {}, false
  for k in pairs(t) do
    if type(k) == "string" then hasstr = true end
    parts[#parts + 1] = math.type(k) == "float" and ("f" .. tostring(k)) or tostring(k)
  end
  if hasstr then table.sort(parts) end
  return table.concat(parts, ",")
end
local function border(t)
  local n = #t
  return ((n == 0 or t[n] ~= nil) and t[n + 1] == nil) and ("ok" .. (n > 0 and "" or "0")) or ("BAD" .. n)
end
local keep = {}
-- warm-up: whatever the two implementations allocate lazily (first use of a library function, a buffer) happens before the first measurement
for _ = 1, 3 do
  local t, line = {}, {}
  for i = 1, 20 do t[i] = i; line[#line + 1] = bytes() end
  local s = table.concat(line, " ") .. tostring(#t) .. keys_of(t) .. border(t)
  keep[#keep + 1] = s
end

-- 1. a table without a hash part: the size after every append, and the bytes
do
  local t = {}
  keep[#keep + 1] = t
  local b0, line = bytes(), {}
  for i = 1, 70 do
    t[i] = i
    line[#line + 1] = (bytes() - b0)
  end
  print("plain", table.concat(line, " "), #t)
end

-- 2. a one-node hash part with one live key, then appends (the key 0 / a negative / beyond 2^31 do not count for the array part)
local first = { 0, -1, -1000, 2 ^ 40 | 0, 2 ^ 31 | 0, 1.5, "s", true, 10, 3 }
for fi, k in ipairs(first) do
  local t = { [k] = "x" }
  keep[#keep + 1] = t
  local b0, line = bytes(), {}
  for i = 1, 40 do
    t[i] = i
    line[#line + 1] = (bytes() - b0)
  end
  print("onenode", fi, table.concat(line, " "), keys_of(t), border(t))
end
-- the same through a deleted entry and a table made by assignments
for fi, k in ipairs(first) do
  local t = {}
  t[k] = "x"
  keep[#keep + 1] = t
  local b0, line = bytes(), {}
  for i = 1, 20 do
    t[i] = i
    line[#line + 1] = (bytes() - b0)
  end
  print("onenode_assign", fi, table.concat(line, " "), keys_of(t), border(t))
  local u = { [k] = "x" }
  u[k] = nil
  keep[#keep + 1] = u
  b0, line = bytes(), {}
  for i = 1, 20 do
    u[i] = i
    line[#line + 1] = (bytes() - b0)
  end
  print("dead", fi, table.concat(line, " "), keys_of(u), border(u))
end

-- 3. two and three nodes (the first of them 0), then appends
for _, ks in ipairs { { 0, -1 }, { 0, 1.5 }, { 0, "s" }, { -5, 2 ^ 40 | 0, 0 }, { 0.5, 1.5, 2.5 } } do
  local t = {}
  for _, k in ipairs(ks) do t[k] = true end
  keep[#keep + 1] = t
  local b0, line = bytes(), {}
  for i = 1, 24 do
    t[i] = i
    line[#line + 1] = (bytes() - b0)
  end
  print("nodes", #ks, table.concat(line, " "), keys_of(t), border(t))
end

-- 4. integer keys of the hash part inside the array range: the append moves them (or not)
for _, ks in ipairs { { 2 }, { 3 }, { 2, 3 }, { 5 }, { 2, 5 }, { 3, 4 }, { 4 }, { 8 }, { 9 }, { 2, 3, 4, 5 } } do
  local t = {}
  for _, k in ipairs(ks) do t[k] = k end
  local b0, line = bytes(), {}
  for i = 1, 12 do
    t[i] = i
    line[#line + 1] = (bytes() - b0)
  end
  keep[#keep + 1] = t
  print("intkeys", table.concat(ks, "+"), table.concat(line, " "), keys_of(t), #t)
end

-- 5. holes: a constructor, a nil store in each position, then the append
for n = 1, 9 do
  for hole = 1, n do
    local t = {}
    for i = 1, n do t[i] = i end
    t[hole] = nil
    local b0 = bytes()
    t[n + 1] = "a"
    local b1 = bytes()
    t[n + 2] = "b"
    keep[#keep + 1] = t
    print("hole", n, hole, b1 - b0, bytes() - b1, keys_of(t), border(t))
  end
end
for n = 1, 9 do
  local t = { 1, 2, 3, 4, 5, 6, 7, 8, 9 }
  for i = n + 1, 9 do t[i] = nil end
  local b0 = bytes()
  t[n + 1] = 1
  t[n + 3] = 3
  t[n + 2] = 2
  keep[#keep + 1] = t
  print("shrunk", n, keys_of(t), border(t), bytes() - b0)
end

-- 6. appends past asize + 1 (not the closed form), sparse keys
for gap = 2, 6 do
  local t = {}
  local b0, line = bytes(), {}
  for i = 1, 5 do
    t[(i - 1) * gap + 1] = i
    line[#line + 1] = (bytes() - b0)
  end
  keep[#keep + 1] = t
  print("gap", gap, table.concat(line, " "), keys_of(t), border(t))
end

-- 7. table.insert / t[#t + 1] / constructors with a vararg tail
do
  local t, u, v = {}, {}, { n = 0 }
  for i = 1, 33 do
    table.insert(t, i)
    u[#u + 1] = i
    v[#v + 1] = i
  end
  keep[#keep + 1] = { t, u, v }
  print("insert", #t, #u, #v, keys_of(t) == keys_of(u), keys_of(v):sub(1, 12))
  local function f(...) return { ... } end
  local function g(...) return { 0, n = select("#", ...), ... } end
  for n = 0, 9 do
    local a = f(table.unpack({ 1, 2, 3, 4, 5, 6, 7, 8, 9 }, 1, n))
    local b = g(table.unpack({ 1, 2, 3, 4, 5, 6, 7, 8, 9 }, 1, n))
    a[#a + 1] = "x"
    b[#b + 1] = "x"
    keep[#keep + 1] = { a, b }
    print("vararg", n, #a, #b, keys_of(a), keys_of(b))
  end
end

-- 8. random op sequences (a fixed generator): appends, nil stores, other integer keys, float keys, strings; the digest of layout and bytes
do
  local seed = 12345
  local function rnd(n) seed = (seed * 1103515245 + 12345) % 2147483648; return seed % n end
  local fl = { 0.5, 1.5, -2.5, 7.25 }
  for round = 1, 40 do
    local t = {}
    local line = {}
    local b0 = bytes()
    for step = 1, 60 do
      local n = #t
      local op = rnd(10)
      if op <= 4 then t[n + 1] = step
      elseif op == 5 then t[rnd(n + 3) + 1] = nil
      elseif op == 6 then t[rnd(12) + 1] = step
      elseif op == 7 then t[fl[rnd(#fl) + 1]] = step
      elseif op == 8 then t[-rnd(3)] = step
      else t[rnd(n + 2)] = step end
      if step % 6 == 0 then line[#line + 1] = bytes() - b0 end
    end
    keep[#keep + 1] = t
    print("random", round, table.concat(line, " "), keys_of(t), border(t))
  end
end
-- 9. a nil store to asize + 1 inserts nothing: no growth, no bytes (a loop long enough for the trace compiler, whose store helper reaches `set_int`)
for n = 0, 9 do
  local grown, last = 0, nil
  for rep = 1, 300 do
    local t = {}
    for i = 1, n do t[i] = i end
    local b0 = bytes()
    t[n + 1] = nil
    t[n + 2] = nil
    rawset(t, n + 1, nil)
    table.insert(t, n + 1, nil)
    table.insert(t, nil)
    grown = grown + (bytes() - b0)
    last = t
  end
  keep[#keep + 1] = last
  print("nilstore", n, grown, keys_of(last), border(last))
end
print("keep", #keep)
