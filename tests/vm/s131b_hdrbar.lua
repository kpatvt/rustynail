-- Section 131B.2 (`hdrbar` bit 4): loops whose peel across barriers is not worth it (little reuse, a table insertion or `#` in every
-- iteration), the same loop head recorded again after its root was flushed (a type change of a loop-carried value), a long loop body,
-- and a loop whose peel is worth it. The output must not depend on any of it.

-- 1. little reuse across an insertion: each iteration appends to a fresh-looking list and reads an unrelated field once
local function fill(n, step)
  local out, acc = {}, step
  for i = 1, n do
    out[#out + 1] = i * 3
    acc = acc + step
  end
  return out, acc
end
local s1 = 0
for r = 1, 6 do
  -- the step is an integer first, then a float: the loop's root is flushed by a hot type exit and its head records again
  local out, acc = fill(4000, r < 4 and 2 or 0.5)
  s1 = s1 + #out + acc
end
print("1", s1)

-- 2. the same with a `#` of a shared table and a store into it
local shared = { n = 0 }
local function grow(n, x)
  local t = shared
  for i = 1, n do
    t[#t + 1] = x
    t.n = t.n + 1
  end
  return #t
end
local s2 = 0
for r = 1, 5 do
  s2 = s2 + grow(3000, r < 3 and r or r + 0.25)
end
print("2", s2, shared.n)

-- 3. a long body (many fields read and written around an insertion)
local P = { a = 1, b = 2, c = 3, d = 4, e = 5, f = 6, g = 7, h = 8 }
local log = {}
local function long(n)
  local s = 0
  for i = 1, n do
    P.a = P.b + i; P.b = P.c - 1; P.c = P.d + 2; P.d = P.e - 2
    P.e = P.f + 1; P.f = P.g - 1; P.g = P.h + 3; P.h = P.a - 3
    s = s + P.a + P.b + P.c + P.d + P.e + P.f + P.g + P.h
    log[#log + 1] = s % 7
    s = s + P.a * 2 + P.b * 3 + P.c * 5 + P.d * 7 + P.e * 11 + P.f * 13 + P.g * 17 + P.h * 19
    s = s % 1000003
  end
  return s
end
print("3", long(5000), #log)

-- 4. a peel that is worth it: invariant field loads around a fresh table's insertions
local cfg = { k = 3, m = 5, base = { 10, 20, 30 } }
local function build(n)
  local sum = 0
  for i = 1, n do
    local p = { x = i, y = cfg.k * i }
    p.z = cfg.m + cfg.base[1] + cfg.base[2] + cfg.base[3]
    sum = sum + p.x + p.y + p.z + cfg.k + cfg.m
  end
  return sum
end
print("4", build(6000))
