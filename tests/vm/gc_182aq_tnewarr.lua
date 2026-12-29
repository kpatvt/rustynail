-- 182AQ `tnewfast` bit 2: array constructors of 1..5 slots allocated inline (two pops off the pool's free lists): contents, the slots
-- behind the constructor (blocks that held other data before), length, growth out of the spare capacity, order, metatables, the
-- collector's count after collections, blocks reused after collections.
local out = {}
local function P(...) local t = table.pack(...) for i = 1, t.n do t[i] = tostring(t[i]) end out[#out + 1] = table.concat(t, ",") end
local V = {} V.__index = V
-- 1: constructors of 1, 2, 3, 4 and 5 slots; read the slots and the ones behind
local function arrs(n)
  local keep, s = {}, 0
  for i = 1, n do
    local a = { i }
    local b = { i, i + 1 }
    local c = { i, "s", 2.5 }
    local d = { i, i * 2, i * 3, i * 4 }
    local e = { i, i, i, i, i }
    keep[1], keep[2], keep[3], keep[4], keep[5] = a, b, c, d, e
    s = s + a[1] + b[2] + c[3] + d[4] + e[5] + #a + #b + #c + #d + #e + (a[2] or 0) + (b[3] or 0) + (c[4] or 0) + (d[5] or 0)
  end
  return s, #keep[2], keep[3][2], select("#", table.unpack(keep[4])), keep[5][5]
end
P(arrs(700))
-- 2: growth behind the constructor: appends past the spare capacity, nil stores, holes
local function grow(n)
  local c, last = 0, nil
  for i = 1, n do
    local t = { i, i }
    t[3] = i; t[4] = i; t[5] = i
    local u = { i }
    u[2] = i; u[3] = i
    local w = { i, i, i }
    w[4] = i; w[5] = i; w[2] = nil
    c = c + #t + #u + (w[4] or 0) + (w[2] and 1 or 0)
    last = t
  end
  local ks = {}
  for k, v in ipairs(last) do ks[#ks + 1] = k .. "=" .. v end
  return c, table.concat(ks, " "), #last
end
P(grow(500))
-- 3: blocks that held other data come back as array parts (garbage values must not leak through the empty slots)
local function dirty(n)
  local leak = 0
  for i = 1, n do
    local g = { i, i, i, i, "x", "y" }
    local h = { a = i, b = i, c = i }
    g[7] = 9
    if i % 97 == 0 then collectgarbage() end
    local t = { i }
    local u = { i, i }
    local v = { i, i, i }
    leak = leak + (t[2] and 1 or 0) + (t[3] and 1 or 0) + (u[3] and 1 or 0) + (v[4] and 1 or 0) + #t + #u + #v
  end
  return leak
end
P(dirty(1500))
-- 3b: a slot of a fresh array part is observable by the collector before the constructor stores it (a call that allocates sits in between)
local function mk(n) local t = { n, n } return t, n end
local function midcall(n)
  local acc = 0
  for i = 1, n do
    local g1 = { i, {}, "s", {} }
    local g2 = { {}, {}, {}, {} }
    if i % 7 == 0 then collectgarbage() end
    local a = { mk(i) }
    local b = { i, mk(i) }
    local c = { i, i, mk(i) }
    acc = acc + #a + #b + #c + b[1] + c[2]
  end
  return acc
end
P(midcall(400))
-- 4: metatables, a table of arrays, a tree of pairs
local function mt(n)
  local s, last = 0, nil
  for i = 1, n do
    local t = setmetatable({ i, i + 1 }, V)
    local u = { t, { i } }
    s = s + t[1] + t[2] + u[2][1]
    last = u
  end
  return s, getmetatable(last[1]) == V, #last
end
P(mt(600))
local function tree(d) if d > 0 then return { tree(d - 1), tree(d - 1) } else return { false } end end
local function count(t) if t[2] then return 1 + count(t[1]) + count(t[2]) else return 1 end end
local tc = 0
for i = 1, 30 do tc = tc + count(tree(7)) end
P(tc)
-- 5: accounting: after full collections the heap is small again and the count does not grow across rounds
local function rounds()
  local prev
  for r = 1, 4 do
    local keep = {}
    for i = 1, 400 do keep[i] = { i, i } end
    keep = nil
    collectgarbage() collectgarbage()
    local kb = collectgarbage("count")
    if prev then P(r, kb <= prev + 8) end
    prev = kb
  end
end
rounds()
print(table.concat(out, "\n"))
