-- section 122B.1: trace formation independent of the collector's timing. Hot loops that allocate (the collector's steps are taken at the
-- loop-head poll and the trace resumes behind it), shape guards of tables whose removed keys a collection turns into dead keys (the zero
-- layout id is filled and the trace resumes at the guard's key compares), closures a trace holds by identity that die (roots until the
-- trace is retired; a full collection the program asks for frees them), and recursion that the collector's shrinking would cut short.
local out = {}
local function P(...)
  local t = table.pack(...)
  for i = 1, t.n do t[i] = tostring(t[i]) end
  out[#out + 1] = table.concat(t, " ")
end

-- 1. a loop that allocates a table per iteration (sunk or not) and strings: many collector steps fall inside it
local function alloc_loop(n)
  local acc, keep = 0, {}
  for i = 1, n do
    local p = { x = i, y = i * 2, s = "k" .. (i % 7) }
    acc = acc + p.x + p.y + #p.s
    if i % 50 == 0 then keep[#keep + 1] = p end
  end
  return acc, #keep, keep[#keep].y
end
P("alloc", alloc_loop(30000))

-- a loop-carried table and a nested loop that both allocate
local function nested(n)
  local best = { v = 0 }
  for i = 1, n do
    local row = {}
    for j = 1, 8 do row[j] = { j = j, v = (i * j) % 101 } end
    for j = 1, 8 do
      if row[j].v > best.v then best = { v = row[j].v, i = i, j = j } end
    end
  end
  return best.v, best.i, best.j
end
P("nested", nested(4000))

-- 2. a table with at least 8 hash keys read in a hot loop (shape guard); keys removed and added between rounds, collections in between
local function shapes(rounds)
  local t = { a = 1, b = 2, c = 3, d = 4, e = 5, f = 6, g = 7, h = 8, i = 9 }
  local sum = 0
  for r = 1, rounds do
    for k = 1, 200 do
      sum = sum + t.a + t.c + t.e + t.g + (t.i or 0)
      local junk = { k, r }
      sum = sum + #junk
    end
    if r % 3 == 0 then t.i = nil else t.i = r end
    if r % 5 == 0 then t["z" .. r] = r; t["z" .. r] = nil end
  end
  return sum
end
P("shapes", shapes(300))

-- 3. closures held by traces by identity, made per round and dropped; a weak table sees them go after an explicit full collection
local weak = setmetatable({}, { __mode = "k" })
local function drive(g, n)
  local s = 0
  for i = 1, n do s = s + g(i) end
  return s
end
local total = 0
-- (closures the main chunk makes once: a trace folds their read-only upvalues and holds them by identity)
do
  local k = 3
  local f = function(x) return x * k + 1 end
  local g = function(i) return f(i) % 13 end
  weak[f], weak[g] = true, true
  for r = 1, 20 do
    total = total + drive(g, 500)
    local junk = {}
    for i = 1, 200 do junk[i] = { i } end
  end
end
do
  local k = 5
  local f = function(x) return x * k + 2 end
  local g = function(i) return f(i) % 11 end
  weak[f], weak[g] = true, true
  for r = 1, 20 do
    total = total + drive(g, 500)
    local junk = {}
    for i = 1, 200 do junk[i] = { i } end
  end
end
P("closures", total)
collectgarbage()
collectgarbage()
local left = 0
for _ in pairs(weak) do left = left + 1 end
P("weak closures left", left)

-- 4. recursion deeper after the collector ran (the stack and the CallInfo list grow again)
local function depth(n)
  if n == 0 then return 0 end
  local t = { n }
  return depth(n - 1) + t[1] % 3
end
local d = 0
for r = 1, 30 do
  d = d + depth(50 + (r % 5) * 40)
  if r % 10 == 0 then collectgarbage() end
end
P("depth", d)

print(table.concat(out, "\n"))
