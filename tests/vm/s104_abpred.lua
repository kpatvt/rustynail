-- Section 104.1 (`abpred`): side recordings that abort `InnerLoop` at the loop a recursive callee always enters first, retried with and without
-- a change of the trace graph; function-entry probes that end `FnShort` the same way every time; results must not depend on the policy.
local function inner(n, d)
  local s = 0
  for i = 1, n do s = s + i * d end
  if d > 0 then s = s + inner(n, d - 1) end
  return s
end

local function branchy(n, d)
  if d > 2 then return d end
  local s = 0
  for i = 1, n do s = s + i end
  return s + d
end

local acc = 0
for i = 1, 30000 do
  if i % 3 == 0 then
    acc = acc + inner(i % 5 + 2, 1)
  elseif i % 7 == 0 then
    acc = acc + branchy(4, i % 5)
  else
    acc = acc + i
  end
end
print("inner", acc)

-- leaf probes: short functions entered from a loop that is not traced (a closure created in the loop body is not recorded)
local function id(x) return x end
local function leaf(x) return id(x) + 1 end
local function leaf2(x, y) if x > y then return id(x - y) end return id(y) - x end
local sum = 0
for i = 1, 20000 do
  local f = function() return i end
  sum = sum + leaf(i) + leaf2(i, 7) + f() - i
end
print("leaf", sum)

-- the same shapes with a value of another type on a late iteration (the guards of the traces must still hold)
local function inner2(n, d)
  local s = 0
  for i = 1, n do s = s + i * d end
  if d > 0 then s = s + inner2(n, d - 1) end
  return s
end
local acc2 = 0
for i = 1, 20000 do
  local d = (i > 15000) and 1.5 or 1
  if i % 4 == 0 then acc2 = acc2 + inner2(3, d) else acc2 = acc2 + 1 end
end
print("mixed", acc2)
