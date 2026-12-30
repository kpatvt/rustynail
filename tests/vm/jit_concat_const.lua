-- CONCAT of constant strings inside hot traces (folded by the trace compiler): the result must be the same string,
-- also across full and young collections, when the result is used as a table key, and behind inlined calls.
-- No literal below spells a result: the trace must keep its own constant alive.
local Bird = {}
function Bird.speak() return "tweet" end
local function parrot() return "hello " .. Bird.speak() end
local function three() return "con" .. Bird.speak() .. "cat" end

-- an equal string built at run time (a result the trace left dangling would differ from it, or hold other bytes)
local function built(...) return table.concat({...}) end

local n, sum = 0, 0
local t = {}
for round = 1, 40 do
  for i = 1, 500 do
    local s = parrot()
    local u = three()
    t[s] = i
    if t[s] == i then n = n + 1 end
    sum = sum + #s + #u
  end
  -- drop every other reference to the results, collect, and reuse the freed memory
  t = {}
  collectgarbage()
  collectgarbage("step")
  local junk = {}
  for j = 1, 300 do junk[j] = built("junk ", j % 10, " xxx"):sub(1, 11) end
  assert(parrot() == built("hel", "lo tw", "eet"), round)
  assert(three() == built("cont", "weet", "cat"), round)
  local s = parrot()
  assert(s:byte(1) == 104 and s:byte(-1) == 116 and #s == 11, s)
end
print(n, sum, parrot(), three())

-- more distinct constant concatenations than can be pinned
local total = 0
for i = 1, 600 do
  local f = assert(load(string.format(
    "local r = 0 for j = 1, 200 do local s = 'a%d' .. 'b' if #s == %d then r = r + 1 end end return r",
    i, #tostring(i) + 2)))
  total = total + f()
  if i % 100 == 0 then collectgarbage() end
end
print(total)
