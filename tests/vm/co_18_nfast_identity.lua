-- Section 109: the coroutine functions take their direct paths (N2 yield, N2b wrap / resume) from inside the library function when the
-- native call path pushed their frame (CIST_NFAST), and every other way of calling them takes the plain library path. Identity of the
-- functions however they are obtained (type, equality, rawequal, table keys, tostring), every call shape (plain, tail call, multiple
-- results, through pcall / xpcall / select / table.unpack / __call / __index / string.gsub, from a C function's callback), errors and hooks.
local co_tab = coroutine
local yield, resume, wrap, create, status = coroutine.yield, coroutine.resume, coroutine.wrap, coroutine.create, coroutine.status
local function show(...) local t = table.pack(...) local s = {} for i = 1, t.n do s[i] = tostring(t[i]) end return t.n .. ":" .. table.concat(s, ",") end

-- identity: the same function from the library table, a local, package.loaded, require, debug.getinfo, an upvalue, a table, varargs
do
  local function via_upvalue() return yield end
  local _, up = debug.getupvalue(via_upvalue, 1)
  local cands = {
    co_tab.yield, yield, package.loaded.coroutine.yield, require("coroutine").yield, debug.getinfo(co_tab.yield, "f").func, up,
    ({yield})[1], select(2, nil, yield), table.unpack({yield}),
  }
  local keys = {}
  keys[yield] = "y"
  keys[resume] = "r"
  keys[wrap] = "w"
  local all = true
  for i, f in ipairs(cands) do
    all = all and type(f) == "function" and f == yield and rawequal(f, co_tab.yield) and keys[f] == "y" and tostring(f) == tostring(yield)
  end
  print("yield identity", #cands, all, keys[resume], keys[co_tab.resume], keys[package.loaded.coroutine.wrap])
  print(type(yield), type(resume), type(wrap), yield == resume, rawequal(yield, resume), tostring(yield):match("^function:") ~= nil)
  local set = {}
  for _, f in ipairs(cands) do set[f] = (set[f] or 0) + 1 end
  local n = 0
  for _ in pairs(set) do n = n + 1 end
  print("distinct keys", n, set[yield])
  local i1, i2 = debug.getinfo(yield, "S"), debug.getinfo(resume, "S")
  print(i1.what, i1.short_src, i2.what, debug.getinfo(yield, "u").nups, debug.getinfo(resume, "u").nparams, debug.getinfo(yield, "u").isvararg)
  print(pcall(string.dump, yield))
  print(pcall(string.dump, resume))
end

-- identity of wrap closures: each wrap makes a new function; the same one keeps its identity through every route
do
  local w1 = wrap(function() while true do yield(1) end end)
  local w2 = wrap(function() while true do yield(2) end end)
  local t = {[w1] = "one", [w2] = "two"}
  local function id(...) return ... end
  print(w1 == w2, w1 == id(w1), rawequal(w1, ({w1})[1]), t[w1], t[id(w2)], t[select(1, w1)], type(w1), debug.getinfo(w1, "S").what)
  print(debug.getinfo(w1, "u").nups, debug.getupvalue(w1, 1) ~= nil, type(select(2, debug.getupvalue(w1, 1))))
  print(pcall(string.dump, w1))
end

-- call shapes of coroutine.yield inside a coroutine
do
  local co = create(function(...)
    local a = yield(...)                       -- plain, one result
    local b, c = yield(a)                      -- two results
    local t = {yield(b, c)}                    -- all results
    print("in co", a, b, c, #t, t[1], t[2], t[3])
    local p1, p2 = pcall(yield, "via pcall")   -- the library path (pcall calls it)
    print("pcall yield", p1, p2)
    local x1, x2 = xpcall(yield, debug.traceback, "via xpcall")
    print("xpcall yield", x1, x2)
    local s = select("#", yield())             -- no values
    print("select", s)
    local r = (function(...) return yield(...) end)("tail")    -- tail call of yield
    print("tail", r)
    local f = yield
    local g = setmetatable({}, {__call = function(self, ...) return f(...) end})
    print("mm call", g("via __call"))
    local h = setmetatable({}, {__index = function(_, k) return yield(k) end})
    print("mm index", h.key)
    print("gsub", (string.gsub("ab", "%w", function(c) return yield(c) end)))
    return "end", ...
  end)
  local r = {}
  local inputs = {{1, 2}, {"A"}, {"B", "C"}, {"D", "E", "F"}, {"pc"}, {"xp"}, {}, {"T"}, {"MC"}, {"IX"}, {"G1"}, {"G2"}}
  r[#r + 1] = show(resume(co, "x", "y"))
  for _, args in ipairs(inputs) do r[#r + 1] = show(resume(co, table.unpack(args))) end
  for _, s in ipairs(r) do print(s) end
  print(status(co), show(resume(co)))
end

-- call shapes of coroutine.resume and of wrap functions
do
  local function gen()
    return function(...)
      local args = {...}
      while true do args = {yield(table.unpack(args))} end
    end
  end
  local co = create(gen())
  local w = wrap(gen())
  print(show(resume(co, 1, 2, 3)), show(w(1, 2, 3)))
  local a, b, c, d = resume(co, 4, 5)
  local e, f, g = w(4, 5)
  print(a, b, c, d, e, f, g)
  print(select("#", resume(co)), select("#", w()), select("#", w(nil, nil)))
  local function tail_resume(...) return resume(co, ...) end
  local function tail_wrap(...) return w(...) end
  print(show(tail_resume(7, 8)), show(tail_wrap(7, 8)), show(tail_resume()), show(tail_wrap()))
  print(show(pcall(resume, co, 9)), show(pcall(w, 9)), show(xpcall(w, print, 10)))
  print(show(table.unpack({resume(co, 11, 12)})), show(table.unpack({w(11, 12)})))
  local mt = setmetatable({}, {__call = function(_, ...) return w(...) end})
  print(show(mt(13)), show(select(2, resume(co, 14))))
  print(show(string.gsub("xy", "%w", w)))
  local s = 0
  for i = 1, 100 do s = s + w(i) + select(2, resume(co, i)) end
  print("loop", s)
end

-- errors: of the coroutine, of the resume itself, through wrap; yield outside a coroutine / across a C boundary
do
  print(pcall(yield, 1))
  print(pcall(function() return yield(1) end))
  print(resume(create(function() error("boom") end)))
  print(pcall(wrap(function() error("boom2") end)))
  print(pcall(wrap(function() error({}) end)))
  print(pcall(resume, 42))
  print(pcall(resume))
  local co = create(function() return 1 end)
  resume(co)
  print(resume(co))
  local w = wrap(function() return 1 end)
  w()
  print(pcall(w))
  local self
  self = create(function() return resume(self) end)
  print(resume(self))
  local w2
  w2 = wrap(function() return w2() end)
  print(pcall(w2))
  print(resume(create(function() return table.sort({3, 2, 1}, function(a, b) yield() return a < b end) end)))
  print(resume(create(function() return string.gsub("a", "a", yield) end)))
  print(select("#", resume(create(function() return (function() return yield() end)() end))))
end

-- hooks: a hook set before the call (the native call path declines) and a hook set by the coroutine while it runs
do
  local calls = 0
  local function hook(ev) local i = debug.getinfo(2, "f") if i and (i.func == yield or i.func == resume) then calls = calls + 1 end end
  local co = create(function() for i = 1, 3 do yield(i) end end)
  debug.sethook(hook, "cr")
  local r = {}
  for _ = 1, 4 do r[#r + 1] = show(resume(co)) end
  debug.sethook()
  print(table.concat(r, " "), calls > 0)
  local w = wrap(function()
    debug.sethook(function() end, "r")
    yield(1)
    debug.sethook()
    return 2
  end)
  print(w(), w(), debug.gethook())
end

-- many switches with every wanted count, and a GC cycle in between (the frames of the direct paths keep nothing alive)
do
  local w = wrap(function() local n = 0 while true do n = n + 1 yield(n, n * 2, n * 3) end end)
  local co = create(function() local n = 0 while true do n = n + 1 yield(n, -n) end end)
  local s1, s2 = 0, 0
  for i = 1, 300 do
    local a = w()
    local b, c = w()
    local _, d, e = resume(co)
    s1 = s1 + a + b + c
    s2 = s2 + d + e
    if i % 100 == 0 then collectgarbage() end
  end
  print("switches", s1, s2)
end
