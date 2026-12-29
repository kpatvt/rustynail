-- Section 111A.3 (`sinkdead`): sunk tables that only dead slots name at an exit are not built; a table that a live slot names (a local of a
-- suspended caller, a value the code behind the exit reads) must be.

-- 1. tables made by an inlined source and rejected by a predicate: garbage in the dead temporaries of the suspended frames
local function source(n)
  local i = 0
  return function()
    if i >= n then return nil end
    i = i + 1
    return { id = i, kind = i % 4, val = i * 3 % 17 }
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
  local n, s = 0, 0
  for v in src do n = n + 1; s = s + v end
  return n, s
end
for k = 0, 3 do
  print(k, count(map(function(r) return r.val + r.id end, filter(function(r) return r.kind == k end, source(1500)))))
end

-- 2. a table live in a local of the caller while the callee leaves the trace: no slot of the callee names it, the caller reads it after the call
local function chk(j)
  if j % 97 == 0 then return j .. "" end
  return j
end
local function user(j)
  local p = { a = j, b = j + 1 }
  local q = chk(j)
  return p.b + p.a + (tonumber(q) or 0)
end
local s = 0
for j = 1, 3000 do s = s + user(j) end
print("user", s)

-- 3. a table live in a local with a dead copy left in the slots of a returned callee: an exit behind the call must build it
local hits = 0
local function peek(t) return t.x end
local function user2(j)
  local p = { x = j, y = 2 * j }
  local v = peek(p)
  if j % 89 == 0 then hits = hits + 1 end
  return v + p.y
end
s = 0
for j = 1, 3000 do s = s + user2(j) end
print("user2", s, hits)

-- 4. a rejected table that the code behind the exit still reads through another slot (the exit is in the predicate, the consumer follows)
local function first(pred, src)
  while true do
    local v = src()
    if v == nil then return nil end
    local keep = v
    if pred(v) then return keep.id + v.val end
  end
end
local total = 0
for k = 1, 40 do
  total = total + (first(function(r) return r.id % 61 == k end, source(200)) or 0)
end
print("first", total)

-- 5. the same shapes under a varying predicate (the callee guard of the loop trace fails, the table crosses a chain of side traces)
local preds = {
  function(r) return r.kind == 1 end,
  function(r) return r.val > 8 end,
  function(r) return r.id % 5 == 0 end,
}
for round = 1, 3 do
  for i = 1, #preds do
    print(round, i, count(map(function(r) return r.val end, filter(preds[i], source(700)))))
  end
end
