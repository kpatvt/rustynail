-- 5.4 `#t` whose border is found by a binary search below the array limit (inline in compiled code). The search moves the limit
-- only when the border is above half of the array; the later `#t` (after a store at the end of the array) shows whether it did.
local ck = 0
local function mix(x) ck = (ck * 31 + x + 7) % 1000000007 end

local function probe8(k)
  local t = {1, 2, 3, 4, 5, 6, 7, 8}
  for i = 8, k + 1, -1 do t[i] = nil end
  mix(#t)
  mix(#t)
  t[8] = 1
  mix(#t)
end
local function probe6(k)
  local t = {1, 2, 3, 4, 5, 6}
  for i = 6, k + 1, -1 do t[i] = nil end
  mix(#t)
  t[6] = 1
  mix(#t)
end
local function probe_n(t, n, k)
  for i = 1, n do t[i] = i end
  for i = n, k + 1, -1 do t[i] = nil end
  mix(#t)
  t[n] = 1
  mix(#t)
  t[n] = nil
  mix(#t)
end
for i = 1, 6000 do
  probe8(i % 8)
  probe6(i % 6)
  local n = 1 + i % 17
  probe_n({}, n, i % n)
end
print("probe", ck)

-- a stack of one table: the limit stays high while the stack shrinks
local stack = {1, 2, 3, 4, 5, 6, 7, 8, 9}
local function push(v) stack[#stack + 1] = v end
local function pop()
  local n = #stack
  local v = stack[n]
  stack[n] = nil
  return v
end
for i = 1, 4000 do
  local m = i % 13
  while #stack > m do mix(pop() or 0) end
  for j = #stack + 1, m do push(j) end
  mix(#stack)
end
print("stack", ck)
