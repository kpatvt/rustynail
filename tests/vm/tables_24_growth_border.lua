-- Append growth of the array part and the first two string keys of an object (the closed-form growth steps): '#', next order and
-- values against the reference, including the 5.4 array limit ('#' lowers it, a later append grows from the real size).
local function order(t)
  local p = {}
  for k, v in next, t do
    p[#p + 1] = tostring(k) .. "=" .. (type(v) == "table" and ("t" .. tostring(v.id)) or tostring(v))
  end
  return table.concat(p, " ")
end

-- appends by every store form, the border after each one
for _, form in ipairs({ "len", "index", "insert", "rawset" }) do
  local t, b = {}, {}
  for i = 1, 70 do
    if form == "len" then t[#t + 1] = i
    elseif form == "index" then t[i] = i
    elseif form == "insert" then table.insert(t, i)
    else rawset(t, i, i) end
    b[#b + 1] = #t
  end
  print(form, table.concat(b, ","))
  print(order(t))
end

-- the last slots cleared ('#' moves the limit), then appends at and past the real size
for _, n in ipairs({ 3, 4, 5, 7, 8, 9, 15, 16, 17, 31, 32, 33 }) do
  for clear = 1, math.min(n, 6) do
    local t = {}
    for i = 1, n do t[i] = i end
    for i = n, n - clear + 1, -1 do t[i] = nil end
    local out = { #t }
    local p = 1
    while p < n do p = p * 2 end
    t[p + 1] = "x"; out[#out + 1] = #t
    t[p + 2] = "y"; out[#out + 1] = #t
    for i = 1, p do t[i] = t[i] or -i; out[#out + 1] = #t end
    t[p + 3] = "z"; out[#out + 1] = #t
    print(n, clear, table.concat(out, ","))
    print(order(t))
  end
end

-- holes, keys in the hash part (no integer, or integers that never count), then appends
for n = 0, 12 do
  for _, extra in ipairs({ "s", "zero", "neg", "big", "float", "int", "dead", "hole" }) do
    local t = {}
    if extra == "s" then t.a = 1; t.b = 2
    elseif extra == "zero" then t[0] = 1
    elseif extra == "neg" then t[-1] = 1
    elseif extra == "big" then t[1 << 40] = 1
    elseif extra == "float" then t[1.5] = 1
    elseif extra == "int" then t[100] = 1
    elseif extra == "dead" then t.a = 1; t.a = nil end
    for i = 1, n do t[i] = i end
    if extra == "hole" and n > 1 then t[n // 2] = nil end
    local b = {}
    for i = n + 1, n + 20 do
      t[i] = i
      local len = #t
      assert(len == 0 or t[len] ~= nil)
      assert(t[len + 1] == nil)
      b[#b + 1] = (extra == "int" or extra == "hole") and "" or len
    end
    print(n, extra, table.concat(b, ","))
    print(order(t))
  end
end

-- fresh objects: the first two string keys (including a re-set, a nil and a deleted first key), collectable values
local keep = {}
local C = {}
C.__index = C
for i = 1, 3000 do
  local o = setmetatable({}, C)
  o.x = { id = i }
  o.y = "s" .. i
  if i % 3 == 0 then o.z = i end
  local p = {}
  p.a = nil
  p.b = { id = -i }
  p.b = { id = i }
  if i % 2 == 0 then p.b = nil; p.c = { id = 2 * i } else p.c = { id = 3 * i }; p.a = { id = i } end
  local l = {}
  for j = 1, i % 11 do l[#l + 1] = { id = j } end
  keep[#keep + 1] = { o = o, p = p, l = l }
  if #keep > 200 then table.remove(keep, 1) end
  if i % 97 == 0 then
    print(i, order(o), "|", order(p), "|", #l, order(l))
  end
end
collectgarbage()
local sum = 0
for _, e in ipairs(keep) do
  sum = sum + e.o.x.id + (e.p.c.id or 0) + #e.l
  for _, v in ipairs(e.l) do sum = sum + v.id end
end
print(#keep, sum)

-- '#' of an array built by appends and shortened again, several times
local t = {}
local b = {}
for round = 1, 6 do
  for i = 1, round * 7 do t[#t + 1] = i end
  b[#b + 1] = #t
  for i = 1, round * 5 do t[#t] = nil end
  b[#b + 1] = #t
end
print(table.concat(b, ","))
print(order(t))
