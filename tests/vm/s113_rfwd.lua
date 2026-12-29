-- Section 113C: forwarding while recording (the recorder's memory log with an index per key, barriers, tables allocated on the trace).
-- Every function is hot enough to be traced; the checks after each loop read the heap in the interpreter.

-- 1. a table allocated on the trace grows: the header loads in front of the growth are no source behind it
local keep = {}
local function grow(n)
  local s = 0
  for i = 1, n do
    local t = {}
    t[1] = i
    t[2] = i + 1
    local y = t[1]
    t[3] = i + 2 -- the array part moves
    t[1] = y + 100 -- through the header loads of the new array
    keep[(i & 3) + 1] = t
    s = s + t[1] + t[3]
  end
  return s
end
print("grow", grow(300))
do
  local s = 0
  for j = 1, 4 do
    s = s + keep[j][1] * j + keep[j][2] + keep[j][3]
  end
  print("grow kept", s)
end

-- 2. new keys in a table allocated on the trace: the node vector moves, the fields keep their values
local kept2 = {}
local function fields(n)
  local s = 0
  for i = 1, n do
    local o = {}
    o.a = i
    local a1 = o.a
    o.b = a1 + 1
    o.c = o.a + o.b
    o.d = 4
    o.e = 5
    o.a = o.a + o.e -- a store behind four insertions
    kept2[(i % 5) + 1] = o
    s = s + o.a + o.b + o.c
  end
  return s
end
print("fields", fields(300))
do
  local s = 0
  for j = 1, 5 do
    local o = kept2[j]
    s = s + o.a * 3 + o.b * 5 + o.c * 7 + o.d + o.e
  end
  print("fields kept", s)
end

-- 3. an existing table grows on the trace: a barrier for everything known about it
local function append(t, n)
  for i = 1, n do
    local y = t[1]
    t[#t + 1] = i
    t[1] = y + 1
  end
end
do
  local t = { 7 }
  append(t, 500)
  print("append", t[1], #t, t[#t], t[250])
end

-- 4. the same key of two table refs that are one table: a store through one stands between the loads through the other
local function alias(a, b, n)
  local s = 0
  for i = 1, n do
    local x = a.v
    b.v = x + 1
    s = s + a.v
  end
  return s
end
do
  local t = { v = 1 }
  print("alias same", alias(t, t, 300), t.v)
  local u, w = { v = 1 }, { v = 10 }
  print("alias other", alias(u, w, 300), u.v, w.v)
end

-- 5. array elements: the same index and a provably different one, one table and two refs of it
local function elems(a, b, n)
  local s = 0
  for i = 1, n do
    local k = (i % 6) + 1
    local x = a[k]
    b[k + 1] = x + i -- another index: no store to a[k]
    s = s + a[k]
    b[k] = s % 13 -- the same index: may be a[k]
    s = s + a[k]
  end
  return s
end
do
  local t = { 1, 2, 3, 4, 5, 6, 7, 8 }
  print("elems same", elems(t, t, 300), t[1], t[4], t[7])
  local u, w = { 1, 2, 3, 4, 5, 6, 7, 8 }, { 1, 2, 3, 4, 5, 6, 7, 8 }
  print("elems other", elems(u, w, 300), u[3], w[3], w[7])
end

-- 6. upvalues: a store, a load of it, a store through another closure's view of the same upvalue
local up = 0
local function bump()
  up = up + 3
end
local function upv(n)
  local s = 0
  for i = 1, n do
    up = i
    s = s + up
    bump()
    s = s + up
  end
  return s
end
print("upv", upv(300), up)

-- 7. a store of nil and the load behind it, a field that comes and goes
local function nils(o, n)
  local s = 0
  for i = 1, n do
    o.x = i
    if o.x then
      s = s + o.x
    end
    o.x = nil
    if o.x == nil then
      s = s + 1
    end
    o.x = 0
  end
  return s
end
print("nils", nils({ x = 0 }, 300))

-- 8. a side trace with loads of the parent's tables around an allocation that does not escape (sunk) and one that does
local sink_keep
local function vec(x, y)
  return { x = x, y = y }
end
local function sides(p, n)
  local s = 0
  for i = 1, n do
    local v = vec(p.x + i, p.y - i)
    if i % 3 == 0 then
      local w = vec(v.x * 2, p.x)
      sink_keep = w
      s = s + w.x + p.y
    else
      s = s + v.y + p.x
    end
    p.y = p.y + 1
  end
  return s
end
do
  local p = { x = 3, y = 4 }
  print("sides", sides(p, 600), p.y, sink_keep.x, sink_keep.y)
end

-- 9. string keys held in variables: a store through a dynamic key stands in front of every constant key
local function dyn(o, keys, n)
  local s = 0
  for i = 1, n do
    local k = keys[(i % 3) + 1]
    local a = o.a
    o[k] = a + i
    s = s + o.a + o.b
  end
  return s
end
print("dyn", dyn({ a = 1, b = 2, c = 3 }, { "a", "b", "c" }, 300))

-- 10. the metatable of a table allocated on the trace is set behind a field access
local mt = {
  __index = function(_, k)
    return #k
  end,
}
local function meta(n)
  local s = 0
  for i = 1, n do
    local o = { p = i }
    local a = o.p
    setmetatable(o, mt)
    s = s + a + o.p + o.missing
  end
  return s
end
print("meta", meta(300))

-- 11. a table allocated on the trace is stored and comes back through another ref of the box: a growth through the first ref moves the
-- array under the second
local function escape(a, b, n)
  local s = 0
  for i = 1, n do
    local t = {}
    t[1] = i
    t[2] = i + 1
    a.t = t
    local u = b.t
    local y = u[1]
    t[3] = i + 2
    u[1] = y + 100
    s = s + u[1] + t[1] + t[3]
  end
  return s
end
do
  local box = {}
  print("escape", escape(box, box, 300), box.t[1], box.t[2], box.t[3])
end
