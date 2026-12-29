-- section 129B.1 (`closrec`): closures made on hot paths that a trace records as `LIB closure`, under the test harness's thresholds.
-- Each factory is a small function inlined into a hot loop; the values checked depend on which upvalue holds what, on when a captured
-- local changes, and on whether a closure shares an upvalue with its parent.

-- 1. two captured registers of different types right before the RETURN (swapping them breaks `it`)
local function from_list(t)
  local i = 0
  return function()
    i = i + 1
    return t[i]
  end
end
local s1 = 0
for k = 1, 3000 do
  local it = from_list({ k, 2 * k, 3 * k })
  s1 = s1 + it() + it() * 2 + it() * 3
end
print("two", s1)

-- 2. a captured local written after the closure is made (the closure must see the late value: not recordable as a closed upvalue)
local function late(v)
  local n = v
  local f = function() n = n + 1; return n end
  n = n * 10
  return f
end
local s2 = 0
for k = 1, 3000 do
  local f = late(k)
  s2 = s2 + f() + f()
end
print("late", s2)

-- 3. no upvalues (a fresh object every time: identity differs, behaviour equal)
local function getter() return function(r) return r.v end end
local s3, same = 0, 0
local prev
for k = 1, 3000 do
  local g = getter()
  if g == prev then same = same + 1 end
  prev = g
  s3 = s3 + g({ v = k })
end
print("none", s3, same)

-- 4. a float and a Lua closure captured; a string and an integer
local function scaler(x, f) return function(y) return f(x * y) end end
local function flr(z) return z // 1 end
local function tagger(s, n) return function(m) return s .. (n + m) end end
local s4, s4s = 0, 0
for k = 1, 3000 do
  s4 = s4 + scaler(k + 0.25, flr)(4)
  s4s = s4s + #tagger("k" .. (k % 7), k)(1)
end
print("mixed", s4, s4s)

-- 5. an upvalue inherited from the enclosing closure: the child shares the parent's upvalue (a write through one is seen by the other)
local function counter()
  local c = 0
  local function make()
    return function() c = c + 1; return c end
  end
  return make, function() return c end
end
local make, peek = counter()
local s5 = 0
for k = 1, 3000 do
  local inc = make()
  s5 = s5 + inc() + peek()
end
print("inherited", s5, peek())

-- 6. three and four captures
local function three(a, b, c) return function() return a * 100 + b * 10 + c end end
local function four(a, b, c, d) return function() return ((a * 7 + b) * 7 + c) * 7 + d end end
local s6 = 0
for k = 1, 3000 do
  s6 = s6 + three(k % 3, k % 5, k % 7)() + four(k % 2, k % 3, k % 4, k % 5)()
end
print("many", s6)

-- 7. closures made by the main chunk's loop (no upvalue; and a closure that captures a loop-body local, closed at the iteration's end)
local fs = {}
local s7 = 0
for k = 1, 3000 do
  local x = k * 3
  fs[k % 8 + 1] = function() return x end
  local h = function(y) return y + 1 end
  s7 = s7 + h(k) + fs[k % 8 + 1]()
end
print("main", s7, fs[1](), fs[8]())

-- 8. a closure that never leaves the trace (made and called in the loop body) and one that escapes into a table
local function adder(n) return function(m) return n + m end end
local keep = {}
local s8 = 0
for k = 1, 3000 do
  local f = adder(k)
  s8 = s8 + f(1)
  if k % 375 == 0 then keep[#keep + 1] = adder(-k) end
end
local s8k = 0
for _, f in ipairs(keep) do s8k = s8k + f(0) end
print("sink", s8, s8k, #keep)
