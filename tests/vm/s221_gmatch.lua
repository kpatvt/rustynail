-- Section 221 (`hdrbar` bit 5): a small `gmatch` loop with an insertion is left to the worth rule (it runs a few times per entry).
local lines = {}
for i = 1, 400 do
  lines[i] = "w" .. (i % 7) .. " x y z " .. (i % 3)
end
local n, last = 0, {}
for r = 1, 4 do
  for i = 1, #lines do
    local out = {}
    for w in lines[i]:gmatch("%w+") do
      out[#out + 1] = w
    end
    n = n + #out
    last = out
  end
end
print(n, table.concat(last, ","))
