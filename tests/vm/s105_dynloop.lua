-- Section 105 (`loopdebt`, `dynpol` bits 5 / 7): prototypes compiled by their own loop back-edges (the sampling tick's phase is not
-- involved), also inside coroutines; `dynunroll` sites whose body holds a generic `for`, or a loop and a table-loaded callee, next to the
-- nested numeric shape that stays unrolled. Trip counts change between calls.

-- a loop function called a few times between other loops (its debt, not the tick, compiles it)
local function enc(s)
  local t = {}
  for i = 1, #s, 3 do
    local a, b, c = s:byte(i, i + 2)
    t[#t + 1] = (a or 0) + (b or 0) * 2 + (c or 0) * 3
  end
  return #t, t[1], t[#t]
end
local function dec(n)
  local acc = 0
  local i = 0
  while i < n do i = i + 1; acc = (acc * 31 + i) % 1000003 end
  return acc
end
local msg = string.rep("abcdefghij", 20)
local tot = 0
for r = 1, 40 do
  local n, f, l = enc(msg:sub(1, 100 + r))
  tot = (tot + n + f + l + dec(150 + r)) % 1000003
end
print("enc/dec", tot)

-- loops in coroutine bodies (the debt fires in a resumed coroutine)
local gen = coroutine.wrap(function()
  local k = 0
  while true do
    local s = 0
    for i = 1, 60 do s = s + i * k end
    k = k + 1
    coroutine.yield(s)
  end
end)
local g = 0
for _ = 1, 50 do g = (g + gen()) % 1000003 end
print("gen", g)

-- regex shape: a callee loop with a data trip count whose body runs a generic `for` and calls
local function hit(set, c) return set[c] ~= nil end
local function step(states, input)
  local live = { 1 }
  for i = 1, #input do
    local c = input:sub(i, i)
    local nxt = {}
    for _, s in ipairs(live) do
      local st = states[s]
      if st and (st.any or hit(st.set, c)) then nxt[#nxt + 1] = st.out end
    end
    live = nxt
    if #live == 0 then return false end
  end
  return #live
end
local states = {
  { set = { a = true, b = true }, out = 2 },
  { any = true, out = 3 },
  { set = { c = true }, out = 1 },
}
local words = { "abc", "ab", "abcab", "a", "bca", "abcabca", "cc", "bac" }
local m = 0
for r = 1, 400 do
  local w = words[r % #words + 1]
  m = m + (step(states, w) or 0)
end
print("step", m)

-- events shape: a callee loop with a data trip count whose body runs a numeric loop and calls a handler loaded from a table
local bus = { lists = {} }
function bus:emit(names, x)
  local total = 0
  for ci = 1, #names do
    local list = self.lists[names[ci]]
    if list then
      local n = #list
      for i = 1, n do
        local h = list[i]
        total = total + h.fn(x, i)
      end
    end
  end
  return total
end
local function mk(k) return { fn = function(x, i) return x * k + i end } end
bus.lists.a = { mk(1), mk(2) }
bus.lists.b = { mk(3) }
bus.lists.c = { mk(4), mk(5), mk(6) }
local chains = { { "a" }, { "a", "b" }, { "c", "a", "b" }, { "b" }, { "c" } }
local e = 0
for r = 1, 600 do e = (e + bus:emit(chains[r % #chains + 1], r)) % 1000003 end
print("emit", e)

-- nbody shape: nested numeric loops with an upvalue callee (stays unrolled)
local sqrt = math.sqrt
local function adv(b, n)
  local s = 0.0
  for i = 1, n do
    local bi = b[i]
    for j = i + 1, n do
      local d = bi - b[j]
      s = s + sqrt(d * d + 1.0)
    end
  end
  return s
end
local bodies = { 1.0, 2.5, -3.0, 4.25, 0.5 }
local z = 0.0
for r = 1, 300 do z = z + adv(bodies, 3 + r % 3) end
print("adv", string.format("%.6f", z))
