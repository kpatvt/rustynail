-- section 110.4 (`cloop` bit 3): counted loops whose carried values live in spill slots (values only snapshots read: the string or table
-- of the last iteration in a dead local), assembled with the counted tail; the carries are read after the loop ends and after guard exits.
local fmt, sub, byte = string.format, string.sub, string.byte
local out = {}
local function P(...) local t = table.pack(...) for i = 1, t.n do t[i] = tostring(t[i]) end out[#out + 1] = table.concat(t, ",") end
local K = 96
local S, ring = {}, {}
for k = 1, K do S[k] = "the quick brown fox jumps over " .. k .. " dog" end
local function copy(n)
  local acc = 0
  for o = 1, n do
    for k = 1, K do
      local r = fmt("%s", S[k])
      ring[k] = r
      acc = acc + #r
    end
  end
  return acc, ring[1], ring[K]
end
P(copy(9))
-- the carried string is read after the loop
local function last(t, n)
  local r, acc = "", 0
  for i = 1, n do
    r = t[i]
    acc = acc + #r
  end
  return r, acc
end
P(last(S, K), last(S, 1), last(S, 0))
-- several carried objects: a string, a table and a number per iteration; a guard exit in the middle (a number where a string was)
local T = {}
for k = 1, K do T[k] = { v = k, s = S[k] } end
local function many(objs, n)
  local ps, po, pn, acc = "", nil, 0, 0
  for i = 1, n do
    local o = objs[i]
    local s = o.s
    acc = acc + #s + o.v
    ps, po, pn = s, o, o.v
  end
  return ps, po and po.v, pn, acc
end
P(many(T, K))
for r = 1, 3 do P(many(T, K - r)) end
T[40].s = 12345
P(pcall(many, T, K))
T[40].s = "x"
P(many(T, K))
-- a table store with a barrier in the loop and a carried string
local function fill(dst, n)
  local prev, c = "", 0
  for i = 1, n do
    local s = S[i]
    dst[i] = s
    if #prev > 0 then c = c + byte(prev, 1) end
    prev = s
  end
  return prev, c
end
for r = 1, 4 do P(fill({}, K - r)) end
print(table.concat(out, "\n"))
