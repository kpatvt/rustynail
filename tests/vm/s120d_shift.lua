-- Section 120D (S4): variable shifts in hot loops (BMI2 `shlx` / `shrx` with the count in the scratch register, else `shl` / `shr`
-- by `cl`): counts of every sign and size, 0, 63, 64, i64::MIN, values with the top bit set, many live values around the shift.
local counts = {}
for c = -70, 70 do counts[#counts + 1] = c end
counts[#counts + 1] = math.mininteger
counts[#counts + 1] = math.maxinteger
local vals = { 1, -1, 0x7fffffffffffffff, math.mininteger, 0x123456789abcdef, 3, -12345 }
local acc, x = 0, 0
for r = 1, 30 do
  for i = 1, #counts do
    local c = counts[i]
    for j = 1, #vals do
      local v = vals[j]
      local a, b = v << c, v >> c
      x = x ~ a ~ (b * 3) ~ (i + j)
      acc = acc + (a & 0xff) + (b & 0xf)
    end
  end
end
print("shift", acc, x)
-- many live values across a shift (the count register is not taken from the allocation)
local p, q, s, t, u, w = 1, 2, 3, 4, 5, 6
local y = 0
for i = 1, 20000 do
  local c = i % 67 - 2
  p = (p + i) & 0xffff
  q = (q ~ p) + 1
  s = s + (q << c)
  t = t ~ (s >> (c + 1))
  u = u + (t << (63 - c))
  w = w ~ (u >> c)
  y = y + ((p << c) ~ (w >> (c & 7)))
end
print("live", p, q, s, t, u, w, y)
-- the guarded shapes: constant counts and counts loaded from a table
local K = { 0, 1, 63, 64, -1, -64, -63 }
local z = 0
for i = 1, 5000 do
  local k = K[i % #K + 1]
  z = z + (i << k) + (i >> k) + (-i >> k)
end
print("table", z)
