-- Section 121D (`coent` bits 10 / 11): traces that end before a coroutine switch and perform it in their exit stub (the yield of a
-- generator body, the call of a `coroutine.wrap` function in a resumer loop). Values both ways, result counts, callees that change at the
-- switch site, errors after many switches, dead coroutines, hooks set inside the coroutine, tracebacks, collection of suspended coroutines.

local out = {}
local function emit(...)
  local t = table.pack(...)
  for i = 1, t.n do t[i] = tostring(t[i]) end
  out[#out + 1] = table.concat(t, " ")
end

-- a generator loop and a ping-pong loop
local gen = coroutine.wrap(function()
  local n = 0
  while true do n = n + 1; coroutine.yield(n) end
end)
local acc = 0
for _ = 1, 3000 do acc = acc + gen() end
emit("gen", acc)

local pp = coroutine.wrap(function(a)
  while true do a = a * 2 + (coroutine.yield(a) or 0) end
end)
local s = pp(1)
for i = 1, 3000 do s = (s + pp(i % 7)) % 1000003 end
emit("pingpong", s)

-- result counts 0..3 at the wrap call, 0 / 1 values at the yield
local multi = coroutine.wrap(function()
  local i = 0
  while true do
    i = i + 1
    coroutine.yield(i, i * 2, i * 3)
  end
end)
local t0, t1, t2, t3 = 0, 0, 0, 0
for _ = 1, 1500 do
  multi()
  local a = multi(); t1 = t1 + a
  local b, c = multi(); t2 = t2 + b + c
  local d, e, f = multi(); t3 = t3 + d + e + f
  t0 = t0 + 1
end
emit("counts", t0, t1, t2, t3)

local novals = coroutine.wrap(function()
  for _ = 1, 4000 do coroutine.yield() end
  return "end"
end)
local nn = 0
for _ = 1, 4000 do if novals() == nil then nn = nn + 1 end end
emit("novals", nn, novals())

-- the callee at the yield site changes (a light C function, a Lua function, the yield again)
local alt = coroutine.wrap(function()
  local y = coroutine.yield
  local r = 0
  for i = 1, 3000 do
    if i % 3 == 0 then y = math.abs elseif i % 3 == 1 then y = coroutine.yield else y = function(v) return v + 1000 end end
    local v = y(-i)
    if v then r = r + v end
  end
  coroutine.yield("alt-done", r)
end)
local ar = 0
while true do
  local v, extra = alt()
  if v == "alt-done" then emit("alt", extra, ar) break end
  ar = ar + (v or 0)
end

-- the callee at the yield site comes from a table (no branch decides it: the trace reaches its final `CALL` with either)
local fns = { coroutine.yield, math.abs, coroutine.yield, math.floor }
local tsel = coroutine.wrap(function()
  local r = 0
  for i = 1, 3000 do
    local v = fns[i % 4 + 1](-i - 0.5)
    if v then r = r + v end
  end
  coroutine.yield("tsel-done", r)
end)
local tr_ = 0
while true do
  local v, extra = tsel()
  if v == "tsel-done" then emit("tsel", extra, tr_) break end
  tr_ = tr_ + (v or 0)
end

-- the called value at the wrap site changes (another wrap, a plain function, a light C function)
local w1 = coroutine.wrap(function() while true do coroutine.yield(1) end end)
local w2 = coroutine.wrap(function() while true do coroutine.yield(2) end end)
local plain = function() return 3 end
local wa = 0
for i = 1, 3000 do
  local f = (i % 4 == 0) and w2 or (i % 4 == 1) and plain or (i % 4 == 2) and w1 or math.floor
  wa = wa + f(4.5)
end
emit("wrapsite", wa)

-- an error inside the coroutine after many switches (message with position, then the coroutine is dead)
local bad = coroutine.wrap(function()
  for i = 1, 2500 do coroutine.yield(i) end
  error("boom at the end")
end)
local ok, msg = pcall(function()
  local x = 0
  while true do x = x + bad() end
end)
emit("error", ok, msg)
local ok2, msg2 = pcall(bad)
emit("dead", ok2, msg2)
local tbad = coroutine.wrap(function()
  for i = 1, 2000 do coroutine.yield(i) end
  error({ code = 42 })
end)
local ok3, e3 = pcall(function() local x = 0 while true do x = x + tbad() end end)
emit("errtable", ok3, type(e3), e3.code)

-- a count hook on the resumer's thread set by the coroutine (the resumer must see it right behind the switch), removed again later
local main = coroutine.running()
local mcount = 0
local mh = coroutine.wrap(function()
  local i = 0
  while true do
    i = i + 1
    if i == 1500 then debug.sethook(main, function() mcount = mcount + 1 end, "", 1) end
    if i == 1520 then debug.sethook(main) end
    coroutine.yield(i)
  end
end)
local ms = 0
for _ = 1, 3000 do ms = ms + mh() end
emit("mainhook", ms, mcount)

-- a hook set and removed inside the coroutine while the resumer loop runs
local hooked = 0
local hk = coroutine.wrap(function()
  local i = 0
  while true do
    i = i + 1
    if i == 1500 then debug.sethook(function() hooked = hooked + 1 end, "", 7) end
    if i == 1600 then debug.sethook() end
    coroutine.yield(i)
  end
end)
local hs = 0
for _ = 1, 3000 do hs = hs + hk() end
emit("hook", hs, hooked > 0)

-- tracebacks inside the coroutine and of the resumer
local tb = coroutine.wrap(function()
  for i = 1, 2000 do
    if i == 1999 then
      local t = debug.traceback("tb")
      coroutine.yield(select(2, t:gsub("\n", "\n")))
    else
      coroutine.yield(0)
    end
  end
end)
local lines = 0
for _ = 1, 2000 do lines = lines + tb() end
emit("traceback", lines > 0)

-- suspended coroutines collected while traces switch to others
local weak = setmetatable({}, { __mode = "k" })
local live = 0
for r = 1, 40 do
  local c = coroutine.wrap(function() local k = 0 while true do k = k + 1 coroutine.yield(k) end end)
  weak[c] = true
  for _ = 1, 100 do live = live + c() end
  if r % 10 == 0 then collectgarbage() end
end
collectgarbage()
local left = 0
for _ in pairs(weak) do left = left + 1 end
emit("gc", live, left <= 1)

-- coroutine.close of a suspended generator, then a call of its wrap function
local cc = coroutine.create(function() for i = 1, 5000 do coroutine.yield(i) end end)
local csum = 0
for _ = 1, 2000 do local _, v = coroutine.resume(cc) csum = csum + v end
emit("close", csum, coroutine.close(cc), coroutine.status(cc), coroutine.resume(cc))

-- yield across pcall inside the body
local py = coroutine.wrap(function()
  for i = 1, 2000 do
    local ok4, v = pcall(coroutine.yield, i)
    if not ok4 then error(v) end
  end
  return -1
end)
local ps = 0
for _ = 1, 2001 do ps = ps + py() end
emit("pcallyield", ps)

for i = 1, #out do print(out[i]) end
