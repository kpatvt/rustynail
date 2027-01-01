-- Section 221 (`hdrbar` bit 5): a small loop whose body reuses nothing (an append through `#`) keeps its peel. The output must not depend on it.
local function fill(n, step)
  local out = {}
  for i = 1, n do
    out[#out + 1] = i * step
  end
  return #out + out[n]
end
local s = 0
for r = 1, 8 do
  s = s + fill(3000, 2)
end
print(s)
