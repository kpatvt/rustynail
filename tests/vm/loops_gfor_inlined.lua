-- Generic `for` loops inside functions that are inlined into a caller's loop: pairs / ipairs / next / a Lua iterator, leaving by
-- break and return, nil-terminated at once, and with a to-be-closed fourth value.
local pairs, ipairs, next = pairs, ipairs, next
local function sip(t)
  local s = 0
  for i, v in ipairs(t) do s = s + i * v end
  return s
end
local function spairs(t)
  local s = 0
  for k, v in pairs(t) do s = s + v; if k == "stop" then break end end
  return s
end
local function find(t, x)
  for k, v in next, t do if v == x then return k end end
  return "none"
end
local function range(n)
  return function(lim, i) if i < lim then return i + 1, i * 2 end end, n, 0
end
local function srange(n)
  local s = 0
  for i, d in range(n) do s = s + i + d end
  return s
end
local closed = 0
local mt = { __close = function() closed = closed + 1 end }
local function sclose(t)
  local s = 0
  for _, v in next, t, nil, setmetatable({}, mt) do s = s + v end
  return s
end
local sets = { {}, { 1 }, { 1, 2, 3 }, { 4, 5, 6, 7, 8, a = 1 } }
local acc, names = 0, {}
for r = 1, 3000 do
  local t = sets[r % #sets + 1]
  acc = acc + sip(t) + spairs(t) + srange(r % 6) + sclose(t)
  local k = find(t, r % 9)
  names[#names + 1] = r % 500 == 0 and tostring(k) or nil
end
print(acc, closed, table.concat(names, ","))
-- the element type changes once the loops are hot
sets[3][2] = 2.5
for r = 1, 300 do acc = acc + sip(sets[3]) + spairs(sets[3]) end
print(acc)
print(select(2, pcall(function() for r = 1, 100 do sip({ 1, 2, r > 60 and {} or 3 }) end end)))
