-- Section 221 (`hdrbar` bit 5): a small loop whose values change type is flushed, and its re-recording is left to the worth rule again. The
-- output must not depend on it.
local function fill(n, step)
  local out = {}
  for i = 1, n do
    out[#out + 1] = i * step
  end
  return #out + out[n]
end
local s = 0
for r = 1, 8 do
  s = s + fill(3000, r < 5 and 2 or 0.5)
end
print(s)
