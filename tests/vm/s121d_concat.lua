-- Section 121D: concatenations of strings and integers that a trace records with a short result (the helper's fast path writes the
-- integer texts straight into the result): results that grow past 40 bytes while the loop runs, negative and extreme integers, three
-- operands, empty strings, results compared with strings built elsewhere (long and short).
local out = {}
local prefix = string.rep("p", 33)
local hits, longs = 0, 0
for i = 1, 3000 do
  local k = prefix .. i                       -- 34..37 bytes: short; never long here
  local j = prefix .. "xx" .. (i * 1000)      -- crosses 40 bytes once i * 1000 has 6 digits
  local ref = table.concat({ prefix, "xx", tostring(i * 1000) })
  if j == ref then hits = hits + 1 end
  if #j > 40 then longs = longs + 1 end
  if k ~= table.concat({ prefix, tostring(i) }) then hits = hits - 1000000 end
end
out[#out + 1] = string.format("grow %d %d", hits, longs)
-- the trace is recorded while the results are short (35 + 5 characters) and meets long ones (35 + 6) later, without a branch deciding it
local p35 = string.rep("q", 35)
local keep = {}
local nk = 0
local acc2 = 0
for i = 1, 160000 do
  local j = p35 .. (99999 + i // 150000)
  acc2 = acc2 + #j
  if i % 1000 == 0 then nk = nk + 1; keep[nk] = j end
end
local h2, l2 = 0, 0
for k = 1, nk do
  local i = k * 1000
  local ref = table.concat({ p35, tostring(99999 + i // 150000) })
  local tk = { [keep[k]] = true }
  if keep[k] == ref and tk[ref] then h2 = h2 + 1 end
  if #keep[k] > 40 then l2 = l2 + 1 end
end
h2 = h2 * 1000000 + acc2
out[#out + 1] = string.format("cross %d %d", h2, l2)

local acc = 0
local t = {}
for i = 1, 4000 do
  local n = (i % 7 == 0) and math.mininteger or (i % 5 == 0) and math.maxinteger or (i % 3 == 0) and -i or i
  local s = "n" .. n .. "/"
  t[s] = (t[s] or 0) + 1
  acc = acc + #s
end
local keys = 0
for _ in pairs(t) do keys = keys + 1 end
out[#out + 1] = string.format("ints %d %d %s %s", acc, keys, tostring(t["n" .. math.mininteger .. "/"]), tostring(t["n-3/"]))

local e = ""
local c3 = 0
for i = 1, 3000 do
  local s = i .. e .. "z"
  local u = e .. i
  c3 = c3 + #s + #u
  if u ~= tostring(i) then c3 = -1 end
end
out[#out + 1] = "empty " .. c3

for i = 1, #out do print(out[i]) end
