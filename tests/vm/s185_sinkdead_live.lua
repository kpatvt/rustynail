-- Section 185AT: sunk tables named by a live slot and a dead slot at the same exit (`sinkdead` must keep them: one live slot is enough). The exit is a
-- type guard of a value loaded behind a call that returned (the dead copy of the table sits in the slots of the returned callee), and the live local is
-- read after the exit. Separate from s111_sinkdead.lua: a wrongly dropped table in that file's earlier sections stops the program before these run.
local function peek(t) return t.x end
local ki = { 3, 3, 3, 3, 3, 3 }
local kf = { 3, 0.5, 3, 7, 2.5, 3, 4, 5 }

-- 1. one local names the table, the callee's copy is dead behind the call
local function user1(j, kt)
  local p = { x = j, y = 5 }
  local v = peek(p)
  local k = kt[j % #kt + 1]
  return v * k + p.y
end
local s = 0
for j = 1, 4000 do s = s + user1(j, j < 2500 and ki or kf) end
print("user1", s)

-- 2. two locals of the caller name it, the callee holds it in two of its own
local function pair(t)
  local a, b = t, t
  return a.x + b.y
end
local function user2(j, kt)
  local p = { x = j, y = 3 }
  local q = p
  local v = pair(p)
  local k = kt[j % #kt + 1]
  return v // k + q.x + p.y
end
s = 0
for j = 1, 4000 do s = s + user2(j, j < 2500 and ki or kf) end
print("user2", s)

-- 3. the call is a callee of a callee: the exit is in the middle frame, the table is live in the outer one and dead in the returned ones
local function inner(t) return peek(t) + 1 end
local function middle(t, kt, j)
  local v = inner(t)
  local k = kt[j % #kt + 1]
  return v * k
end
local function user3(j, kt)
  local p = { x = j, y = 7 }
  local v = middle(p, kt, j)
  return v + p.y + p.x
end
s = 0
for j = 1, 4000 do s = s + user3(j, j < 2500 and ki or kf) end
print("user3", s)

-- 4. a branch behind the call that goes both ways (an exit whichever way the trace went)
local function user4(j)
  local p = { x = j, y = 5 }
  local v = peek(p)
  if v % 5 == 0 then v = v + 1 end
  if v % 7 == 3 then v = v - 1 end
  return v + p.y + p.x
end
s = 0
for j = 1, 4000 do s = s + user4(j) end
print("user4", s)
