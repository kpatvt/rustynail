-- Section 156J (`coswitch`): the hot direct switch (a coroutine suspended in tier 1's yield row, resumed from compiled code): values and
-- counts, a hook that the coroutine sets on its resumer while it runs, hooks of the coroutine's own thread, GC of dropped suspended
-- coroutines, errors after many switches, yields across pcall, close of suspended coroutines. Same output as the reference in every mode.
local wrap, yield, create, resume, status, close = coroutine.wrap, coroutine.yield, coroutine.create, coroutine.resume, coroutine.status, coroutine.close

-- (1) a hook set on the resumer by the coroutine while it runs: the return event of the switch
local main = coroutine.running()
local ev = 0
local co = wrap(function()
  for i = 1, 4000 do
    if i == 2500 then debug.sethook(main, function() ev = ev + 1 end, "r") end
    if i == 2504 then debug.sethook(main) end
    yield(i)
  end
end)
local s = 0
for i = 1, 4000 do s = s + co() end
print("rehook", s, ev > 0, ev)

-- (2) a hook on the coroutine's own thread, set from outside between switches
local cth
local hits = 0
local c2 = create(function() for i = 1, 4000 do yield(i) end end)
local s2 = 0
for i = 1, 4000 do
  if i == 3000 then debug.sethook(c2, function() hits = hits + 1 end, "", 1) end
  if i == 3010 then debug.sethook(c2) end
  local ok, v = resume(c2)
  s2 = s2 + v
end
print("cohook", s2, hits)

-- (2b) a coroutine that sets a count hook on itself while it runs, then yields with the hook set: the hook must fire on the resumed side
local own = 0
local c3 = wrap(function()
  for i = 1, 3000 do
    if i == 2000 then debug.sethook(function() own = own + 1 end, "", 7) end
    if i == 2040 then debug.sethook() end
    yield(i)
  end
end)
local s3 = 0
for i = 1, 3000 do s3 = s3 + c3() end
print("ownhook", s3, own)

-- (3) counts and values through resume / wrap, with the number of results varying
local g = wrap(function(a, b) local n = 0 while true do n = n + 1 a, b = yield(n, a, b) end end)
local t1, t2, t3, t4 = 0, 0, 0, 0
g(1, 2)
for i = 1, 3000 do
  local x = g(i, -i) t1 = t1 + x
  local y, z = g(i) t2 = t2 + y + z
  local p, q, r = g() t3 = t3 + p + (q == nil and 1 or 0) + (r == nil and 1 or 0)
  local u, v, w, k = g(i, i, i) t4 = t4 + u + v + w + (k == nil and 7 or 0)
end
print("counts", t1, t2, t3, t4)

-- (4) an error after many switches, the dead coroutine, a closed suspended one, a collected one
local e = create(function() for i = 1, 3000 do yield(i) end error("boom") end)
local es = 0
while true do
  local ok, v = resume(e)
  if not ok then print("err", es, v, status(e)) break end
  es = es + v
end
print("dead", resume(e))
local sc = create(function() local x <close> = setmetatable({}, {__close = function() print("closed") end}) for i = 1, 3000 do yield(i) end end)
for i = 1, 3000 do resume(sc) end
print("close", status(sc), close(sc), status(sc))
local made = 0
for i = 1, 200 do
  local d = wrap(function() local big = {i} while true do yield(big[1]) end end)
  for j = 1, 5 do made = made + d() end
end
collectgarbage() collectgarbage()
print("dropped", made)

-- (5) yields across pcall and from a nested function
local pc = wrap(function()
  for i = 1, 1e9 do
    local ok, v = pcall(function() local r = yield(i) if r == 13 then error("x" .. i) end return r end)
    if not ok then yield(v) end
  end
end)
local ps, errs = 0, 0
for i = 1, 3000 do
  local v = pc()
  if type(v) == "string" then errs = errs + 1 else ps = ps + v end
  if i % 13 == 0 then local w = pc(13) if type(w) == "string" then errs = errs + 1 pc() end else pc(0) end
end
print("pcall", ps, errs)

-- (6) `cobody`: chains of generators resumed by frames of other coroutine bodies (the sieve), error / close / traceback through the chain
local function counter()
  return wrap(function() local n = 2 while true do yield(n) n = n + 1 end end)
end
local function filter(p, source)
  return wrap(function()
    while true do
      local n = source()
      if n % p ~= 0 then yield(n) end
    end
  end)
end
local function primes()
  return wrap(function()
    local src = counter()
    while true do
      local p = src()
      yield(p)
      src = filter(p, src)
    end
  end)
end
local function take(n, gen)
  return wrap(function()
    for i = 1, n do
      local v = gen()
      if v == nil then return end
      yield(v)
    end
  end)
end
local pc, pl, psum = 0, 0, 0
for rep = 1, 60 do
  pc = 0
  for p in take(20 + rep % 7, primes()) do pc = pc + 1 pl = p psum = psum + p end
end
print("sieve", pc, pl, psum)

-- an error raised deep in a chain of filters, a traceback taken inside, then the survivors keep working
local bad = 0
local chain = wrap(function()
  local src = counter()
  for i = 1, 3 do src = filter(i + 1, src) end
  local depth = 0
  while true do
    local n = src()
    if n > 400 and bad == 0 then
      bad = 1
      local tb = debug.traceback("tb", 1)
      yield(#tb > 0 and "tb" or "none")
      error("deep" .. n)
    end
    yield(n)
  end
end)
local seen, last = 0, nil
while true do
  local ok, v = pcall(chain)
  if not ok then print("chain error", (tostring(v):gsub("^.-:%d+: ", ""))) break end
  seen = seen + 1 last = v
end
print("chain", seen, last)

-- a recursive generator (resume points inside the recursion, not in a loop), consumed by a frame that is itself a coroutine body
local function walk(t, d)
  if d == 0 then yield(t) return end
  walk(t * 2, d - 1)
  yield(-t)
  walk(t * 2 + 1, d - 1)
end
local outer = wrap(function()
  for round = 1, 30 do
    local g = wrap(function() walk(1, 6) end)
    local acc = 0
    for i = 1, 200 do local v = g() if v == nil then break end acc = acc + v end
    yield(acc)
  end
end)
local tot = 0
for i = 1, 30 do tot = tot + outer() end
print("walk", tot)

-- a suspended chain that is dropped, then collected
for i = 1, 100 do
  local g = take(3, primes())
  g() g()
end
collectgarbage() collectgarbage()
print("chain dropped")

-- (7) the C-call limit met by switches into warmed coroutines (suspended in compiled yields, resumed at depth > 200)
do
  local N, links, cos = 250, {}, {}
  for k = 1, N do
    cos[k] = wrap(function()
      local n = 0
      while true do
        n = n + 1
        local inner = links[k]
        local v = inner and inner() or 0
        yield(v + 1)
      end
    end)
  end
  for k = 1, N do for i = 1, 300 do cos[k]() end end
  for k = 1, N - 1 do links[k] = cos[k + 1] end
  local ok, e = pcall(cos[1])
  print("deepwarm", ok, (tostring(e):gsub("^.-([%a ]+)$", "%1")))
end
