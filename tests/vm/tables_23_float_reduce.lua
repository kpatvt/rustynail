-- Float reductions over arrays in hot loops (the vectorised loop of the trace compiler), with lengths around the vector
-- width and with elements that are not floats in every lane position.
local function sum(t, n, k)
  local s = 0.0
  for i = 1, n do s = s + t[i] * k end
  return s
end
local function dot(a, b, n)
  local s, d = 0.0, 1.0
  for i = 1, n do s = s + a[i] * b[i]; d = d - b[i] end
  return s, d
end
local function idx(t, n)
  local s = 0.0
  for i = 1, n do s = s + (t[i] + i) / 3.0 end
  return s
end
local a, b = {}, {}
for i = 1, 100 do a[i] = i * 0.25; b[i] = (i % 5) + 0.125 end
local acc = 0.0
for r = 1, 4000 do
  local n = r % 41
  acc = acc + sum(a, n, 0.5) + idx(a, n)
  local s, d = dot(a, b, n)
  acc = acc + s + d
end
print(string.format("%.17g", acc))
for pos = 1, 12 do
  for _, v in ipairs({ 7, "2.5", -0.0, 1 / 0 }) do
    local old = a[pos]
    a[pos] = v
    local x = 0.0
    for r = 1, 200 do x = x + sum(a, 37, 0.5) end
    local s, d = dot(a, b, 37)
    print(pos, string.format("%.17g %.17g %.17g %s", x, s, d, tostring(sum(a, pos, 1.0))))
    a[pos] = old
  end
  -- a hole: the error and its message
  local old = a[pos]
  a[pos] = nil
  print(pos, select(2, pcall(sum, a, 37, 0.5)))
  print(pos, select(2, pcall(dot, a, b, 37)))
  print(sum(a, pos - 1, 2.0))
  a[pos] = old
end
-- the bound beyond the array, after the loops are hot
for n = 98, 103 do print(n, pcall(sum, a, n, 1.0)) end
