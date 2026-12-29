-- Section 118 (`coent`): coroutine switches from compiled code: `coroutine.wrap` functions and `coroutine.resume` called by hot loops
-- (the direct switch), `coroutine.yield` called by hot coroutine bodies (the tier-1 inline row), generic `for` over wrap iterators,
-- every wanted-result count, yields of 0 / 1 / several values, statement and expression yields, errors in the body after a switch,
-- dead and running coroutines, yields across `pcall`, metamethod yields, tracebacks and `debug.getinfo` inside switched bodies,
-- collections during switches, `coroutine.close`, hooks set while switching, the C-stack limit. Same output as the reference in every mode.
local wrap, yield, create, resume, status = coroutine.wrap, coroutine.yield, coroutine.create, coroutine.resume, coroutine.status

-- (1) counters: statement yield, expression yield, several values, wanted counts 0..4
local cnt = wrap(function() local n = 0 while true do n = n + 1 yield(n) end end)
local acc = 0
for i = 1, 3000 do acc = acc + cnt() end
print("count", acc)
local echo = wrap(function(a) while true do a = yield(a * 2) end end)
acc = 0
echo(1)
for i = 1, 3000 do acc = acc + echo(i) end
print("echo", acc)
local multi = wrap(function() local i = 0 while true do i = i + 1 yield(i, -i, i * i) end end)
local s1, s2, s3, s4 = 0, 0, 0, 0
for i = 1, 2000 do
  local a = multi() s1 = s1 + a
  local b, c = multi() s2 = s2 + b + c
  local d, e, f = multi() s3 = s3 + d + e + f
  local g, h, k, l = multi() s4 = s4 + g + h + k + (l == nil and 1 or 100)
  multi()
end
print("multi", s1, s2, s3, s4)
local none = wrap(function() while true do yield() end end)
local nils = 0
for i = 1, 2000 do local x, y = none() if x == nil and y == nil then nils = nils + 1 end end
print("none", nils)
local two = wrap(function(...) local t = {...} while true do local a, b = yield(#t) t = {a, b} end end)
local tw = 0
for i = 1, 2000 do tw = tw + two(i, i + 1) end
print("two", tw)

-- (2) generic for over wrap iterators, break, nesting, a generator that ends
local function range(n, step)
  return wrap(function() for i = 1, n, step or 1 do yield(i) end end)
end
local t = 0
for r = 1, 60 do for v in range(100) do t = t + v end end
print("range", t)
t = 0
for r = 1, 60 do
  for v in range(100) do
    if v > 50 then break end
    for w in range(3) do t = t + v * w end
  end
end
print("nested", t)
local function filter(g, p) return wrap(function() for v in g do if p(v) then yield(v) end end end) end
local function map(g, f) return wrap(function() for v in g do yield(f(v)) end end) end
t = 0
for r = 1, 40 do for v in map(filter(range(200), function(x) return x % 3 == 0 end), function(x) return x * x end) do t = t + v end end
print("pipeline", t)

-- (3) errors in the body after switches, dead coroutines, errors of the resume itself
local bad = wrap(function() for i = 1, 1500 do yield(i) end error("boom at end") end)
local ok, err = pcall(function() local s = 0 for i = 1, 2000 do s = s + bad() end return s end)
print("bad", ok, err)
print("dead", pcall(bad))
local tab = wrap(function() for i = 1, 1000 do yield(i) end error({code = 7}) end)
ok, err = pcall(function() for i = 1, 2000 do tab() end end)
print("tab", ok, type(err), err.code)
local self_co
self_co = wrap(function() for i = 1, 1000 do yield(i) end return self_co() end)
ok, err = pcall(function() for i = 1, 2000 do self_co() end end)
print("self", ok, err)
local ret = wrap(function(a) for i = 1, 1000 do a = yield(a) end return "done", a end)
local last
for i = 1, 1001 do last = {ret(i)} end
print("ret", last[1], last[2], pcall(ret))

-- (4) coroutine.resume: result counts, errors as values, dead / running / non-coroutine arguments
local rc = create(function(a) while true do a = yield(a + 1, a + 2, a + 3) end end)
local r1, r2, r3 = 0, 0, 0
for i = 1, 2000 do
  local okk = resume(rc, i) if okk == true then r1 = r1 + 1 end
  local o2, x = resume(rc, i) r2 = r2 + x + (o2 == true and 0 or 1000000)
  local o3, y, z, w = resume(rc, i) r3 = r3 + y + z + w
end
print("resume", r1, r2, r3, status(rc))
local re = create(function() for i = 1, 1000 do yield(i) end error("resume boom") end)
local rs, rlast = 0, nil
for i = 1, 1002 do
  local o, v = resume(re)
  if o then rs = rs + v else rlast = v end
end
print("resume err", rs, rlast, status(re), resume(re))
print("resume bad", pcall(resume, 42), select("#", resume(create(function() end))))
local running = create(function() local co = coroutine.running() for i = 1, 3 do yield(resume(co)) end end)
for i = 1, 3 do print("running", resume(running)) end
local gen = function(n) local co = create(function() for i = 1, n do yield(i) end end) return function() local o, v = resume(co) return v end end
t = 0
for r = 1, 50 do for v in gen(100) do t = t + v end end
print("resume gen", t)

-- (5) yields across pcall, inside metamethods, with to-be-closed variables
local pc = wrap(function()
  local s = 0
  for i = 1, 1500 do
    local okk, v = pcall(function() local x = yield(i) if x % 500 == 0 then error("e" .. x) end return x end)
    if okk then s = s + v else s = s + 1000000 end
  end
  return s
end)
local pv = pc()
for i = 1, 1499 do pv = pc(i) end
print("pcall", pv, pc(1500))
local mt = {__add = function(a, b) return yield(b) end, __index = function(_, k) return yield(k) end}
local obj = setmetatable({}, mt)
local mm = wrap(function() local s = 0 for i = 1, 1000 do s = s + (obj + i) + obj[i] end return s end)
local mv = mm()
for i = 1, 1999 do mv = mm(i % 7) end
print("meta", mv)
local closed = 0
local tb = create(function()
  for i = 1, 600 do
    local c <close> = setmetatable({}, {__close = function() closed = closed + 1 end})
    yield(i)
  end
end)
for i = 1, 400 do resume(tb) end
print("close", coroutine.close(tb), closed, status(tb))

-- (6) introspection inside switched bodies
local dbg = wrap(function()
  local lines = {}
  for i = 1, 1200 do
    if i % 400 == 0 then
      local tr = debug.traceback("tb", 1)
      lines[#lines + 1] = select(2, tr:gsub("\n", "\n"))
      local info = debug.getinfo(1, "Sl")
      lines[#lines + 1] = info.short_src .. ":" .. info.currentline
      lines[#lines + 1] = tostring(coroutine.isyieldable())
    end
    yield(i)
  end
  return table.concat(lines, ",")
end)
for i = 1, 1200 do dbg() end
print("debug", dbg())
local susp = create(function() for i = 1, 1000 do yield(i) end end)
for i = 1, 500 do resume(susp) end
print("suspended", (debug.traceback(susp):gsub("0x%x+", "ADDR")))
local main = coroutine.running()
local peek = wrap(function() for i = 1, 1000 do yield(debug.getinfo(main, 1, "S") ~= nil) end end)
local pk = 0
for i = 1, 1000 do if peek() then pk = pk + 1 end end
print("peek", pk)

-- (7) collections during switches; dropped suspended coroutines
local gc = wrap(function() local keep = {} for i = 1, 2000 do keep[i % 50 + 1] = {i} if i % 300 == 0 then collectgarbage() end yield(#keep) end end)
local gs = 0
for i = 1, 2000 do gs = gs + gc() if i % 700 == 0 then collectgarbage() end end
print("gc", gs)
local made = 0
for r = 1, 300 do
  local g = wrap(function() local big = {r} while true do yield(big[1]) end end)
  for i = 1, 5 do made = made + g() end
end
collectgarbage() collectgarbage()
print("dropped", made)

-- (8) hooks installed while switching, then removed
local hooked = 0
local hk = wrap(function() for i = 1, 3000 do yield(i) end end)
local hs = 0
for i = 1, 3000 do
  if i == 1000 then debug.sethook(function() hooked = hooked + 1 end, "", 100) end
  if i == 2000 then debug.sethook() end
  hs = hs + hk()
end
print("hook", hs, hooked > 0)
local ch = 0
local hk2 = wrap(function() for i = 1, 2000 do if i == 700 then debug.sethook(function() ch = ch + 1 end, "", 50) end if i == 1400 then debug.sethook() end yield(i) end end)
hs = 0
for i = 1, 2000 do hs = hs + hk2() end
print("hook2", hs, ch > 0)

-- (9) the C-stack limit through chains of switches
local function chain(n)
  if n == 0 then return wrap(function() while true do yield(1) end end) end
  local inner = chain(n - 1)
  return wrap(function() while true do yield(inner() + 1) end end)
end
local c50 = chain(50)
local cs = 0
for i = 1, 200 do cs = cs + c50() end
print("chain", cs)
local deep = chain(260)
local okd, ed = pcall(deep)
print("deep", okd, (tostring(ed):gsub("^.-([%a ]+)$", "%1")))
local function rchain(n)
  if n == 0 then return create(function() while true do yield(1) end end) end
  local inner = rchain(n - 1)
  return create(function() while true do local o, v = resume(inner) if not o then error(v, 0) end yield(v + 1) end end)
end
local rd = rchain(260)
local okr0, er0 = resume(rd)
print("rdeep", okr0, (tostring(er0):gsub("^.-([%a ]+)$", "%1")))
-- the C-call count of nested switches: a recursion through wrap starts and resume starts, warmed up in compiled code, then past the limit
local function rec(n)
  local w = wrap(function() yield(n == 0 and 0 or rec(n - 1) + 1) end)
  return w()
end
local rw = 0
for i = 1, 300 do rw = rw + rec(10) end
print("rec warm", rw)
local okr, er = pcall(rec, 250)
print("rec deep", okr, (tostring(er):gsub("^.-([%a ]+)$", "%1")))
local function rrec(n)
  local c = create(function() yield(n == 0 and 0 or select(2, assert(true, rrec(n - 1))) + 1) end)
  local o, v = resume(c)
  if not o then error(v, 0) end
  return v
end
local rr = 0
for i = 1, 300 do rr = rr + rrec(10) end
print("rrec warm", rr)
okr, er = pcall(rrec, 250)
print("rrec deep", okr, (tostring(er):gsub("^.-([%a ]+)$", "%1")))
