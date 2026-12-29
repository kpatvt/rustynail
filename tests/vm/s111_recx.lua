-- Section 111B.6 / 111B.7 (`recx`, `topstub`): the native-recursion protocol where it had no rule. The shapes of a tree-walking evaluator:
-- returns written `RETURN A B k` because the function has a generic `for` (bit 0), a root `return op(eval(l), eval(r))` whose callee is a
-- short pure function (bits 1, 2: the tail call's body recorded in place and returned natively; other callees stitch), `RETURN0` into call
-- sites that want one result (bit 3), a continuation head that consumes all results of the call before it (bit 4), native returns into
-- callers of another function (bit 5), and exits at such consumers (`topstub`). Every case prints values that a wrong frame, `top`, constant
-- table or missing nil fill changes.

local ops = {
  ["+"] = function(a, b) return a + b end,
  ["-"] = function(a, b) return a - b end,
  ["*"] = function(a, b) return a * b end,
  ["/"] = function(a, b) return a // b end,
  ["%"] = function(a, b) return a % b end,
  ["<"] = function(a, b) return a < b and 1 or 0 end,
  ["=="] = function(a, b) return a == b and 1 or 0 end,
  -- not in the pure set: a table access, a vararg count, a call
  ["#"] = function(...) return select("#", ...) end,
  ["t"] = function(a, b) local t = { a, b } return t[1] + t[2] end,
}

local eval, exec
function eval(e, env)
  local k = e[1]
  if k == "num" then return e[2]
  elseif k == "var" then return env.vars[e[2]]
  elseif k == "bin" then return ops[e[2]](eval(e[3], env), eval(e[4], env))
  elseif k == "two" then return e[2], e[3]
  elseif k == "none" then return
  else
    local f = env.fns[e[2]]
    local vars = {}
    for i, a in ipairs(e[3]) do vars[f[1][i]] = eval(a, env) end
    return exec(f[2], { vars = vars, fns = env.fns })
  end
end
function exec(stmts, env)
  for i = 1, #stmts do
    local s = stmts[i]
    local k = s[1]
    if k == "set" then env.vars[s[2]] = eval(s[3], env)
    elseif k == "while" then
      while eval(s[2], env) ~= 0 do
        local r = exec(s[3], env)
        if r then return r end
      end
    elseif k == "if" then
      local r
      if eval(s[2], env) ~= 0 then r = exec(s[3], env) elseif s[4] then r = exec(s[4], env) end
      if r then return r end
    elseif k == "fn" then env.fns[s[2]] = { s[3], s[4] }
    elseif k == "return" then return eval(s[2], env)
    end
  end
end

local function N(v) return { "num", v } end
local function V(n) return { "var", n } end
local function B(op, l, r) return { "bin", op, l, r } end
local function C(f, ...) return { "call", f, { ... } } end

-- fib and a counting loop in the little language
local prog = {
  { "fn", "fib", { "n" }, {
    { "if", B("<", V("n"), N(2)), { { "return", V("n") } } },
    { "return", B("+", C("fib", B("-", V("n"), N(1))), C("fib", B("-", V("n"), N(2)))) },
  } },
  { "fn", "steps", { "n" }, {
    { "set", "c", N(0) },
    { "while", B("<", N(1), V("n")), {
      { "if", B("==", B("%", V("n"), N(2)), N(0)),
        { { "set", "n", B("/", V("n"), N(2)) } },
        { { "set", "n", B("+", B("*", N(3), V("n")), N(1)) } } },
      { "set", "c", B("+", V("c"), N(1)) },
    } },
    { "return", V("c") },
  } },
  { "set", "a", C("fib", N(13)) },
  { "set", "i", N(1) },
  { "set", "best", N(0) },
  { "while", B("<", V("i"), N(120)), {
    { "set", "c", C("steps", V("i")) },
    { "if", B("<", V("best"), V("c")), { { "set", "best", V("c") } } },
    { "set", "i", B("+", V("i"), N(1)) },
  } },
  { "return", B("+", B("*", V("a"), N(1000)), V("best")) },
}
for round = 1, 3 do
  print("interp", round, exec(prog, { vars = {}, fns = {} }))
end

-- floats and integers through the same inlined operators (type exits inside the tail-called body), and operators outside the pure set
local env = { vars = { x = 3, y = 4.5, z = 7 }, fns = {} }
local acc = 0
for i = 1, 400 do
  local op = (i % 5 == 0) and "*" or (i % 7 == 0) and "-" or "+"
  local l = (i % 3 == 0) and V("y") or V("x")
  acc = acc + eval(B(op, l, B("%", N(i), V("z"))), env)
end
print("mixed", acc)
acc = 0
for i = 1, 300 do
  acc = acc + eval(B((i % 4 == 0) and "#" or (i % 9 == 0) and "t" or "+", N(i), N(2)), env)
end
print("impure", acc)

-- errors raised by the tail-called body: the message, and the traceback's view of the tail call
local function try(e)
  local ok, msg = pcall(eval, e, env)
  return ok, (tostring(msg):gsub("^[^:]*:%d+: ", ""))
end
for i = 1, 150 do
  local e = B("/", N(i), N(i % 50 == 0 and 0 or 3))
  local ok, msg = try(e)
  if not ok then print("err", i, msg) end
end
print("err2", try(B("+", N(1), { "num", {} })))
print("err3", try(B("<", N(1), { "num", "x" })))

-- operands with metamethods: the body is no longer pure (the metamethod runs once per evaluation, in order)
local log = 0
local mt = { __add = function(a, b) log = log + 1 return (type(a) == "table" and a.v or a) + (type(b) == "table" and b.v or b) end,
  __lt = function(a, b) log = log + 100 return true end,
  __eq = function(a, b) log = log + 10000 return false end }
local box = setmetatable({ v = 5 }, mt)
local box2 = setmetatable({ v = 6 }, mt)
acc = 0
for i = 1, 200 do
  local l = (i % 10 == 0) and { "num", box } or N(i)
  acc = acc + eval(B("+", l, N(1)), env)
  if i % 25 == 0 then acc = acc + eval(B("<", { "num", box }, { "num", box2 }), env) + eval(B("==", { "num", box }, { "num", box2 }), env) end
end
print("meta", acc, log)
-- string operands (coercion through the string metamethods)
acc = 0
for i = 1, 200 do
  acc = acc + eval(B("+", (i % 20 == 0) and { "num", "10" } or N(i), N(1)), env)
end
print("strarith", acc)

-- a consumer of all results behind a native call: one result, then two, then none (the entry check of the continuation head)
local function pk(a, b, c) return a + (b or 1000) + (c and 100000 or 0) end
local function f(n, m)
  if n == 0 then
    if m == 1 then return 1, 2 elseif m == 2 then return end
    return 1
  end
  return pk(n, f(n - 1, m))
end
local s = 0
for i = 1, 300 do s = s + f(i % 6, 0) end
print("top1", s)
s = 0
for i = 1, 300 do s = s + (f(i % 6, (i % 11 == 0) and 1 or (i % 13 == 0) and 2 or 0) or 0.5) end
print("top2", s)

-- callers of another function that want two results, none, or all of them (the foreign return's count test, and its constants register)
local function leaf(n)
  if n <= 0 then return n end
  return leaf(n - 1) + 1
end
local function user(n)
  local a, b = leaf(n % 5)
  local t = { leaf(n % 3) }
  leaf(n % 2)
  return a + (b == nil and 0.25 or 1e9) + #t * 1000.5 + select("#", leaf(n % 4)) * 0.125
end
s = 0
for i = 1, 400 do s = s + user(i) end
print("foreign", s)

-- `RETURN0` into sites that want one result, two results and none
local function walk(t, d)
  if d == 0 then return end
  for i = 1, #t do
    local r = walk(t, d - 1)
    if r ~= nil then return r end
  end
end
local function wuser(d)
  local a, b = walk({ 1, 2 }, d)
  walk({ 1 }, d)
  return (a == nil and 1 or 100) + (b == nil and 10 or 1000)
end
s = 0
for i = 1, 300 do s = s + wuser(i % 4) end
print("nilfill", s)

-- a long return inside a generic `for` whose closing value is pending: the close must run at the return (never a plain return)
if _VERSION ~= "Lua 5.3" then
  local closed = 0
  local cmt = { __close = function() closed = closed + 1 end }
  local function it(st, i) if i < st.n then return i + 1 end end
  local function gen(n) return it, { n = n }, 0, setmetatable({}, cmt) end
  local function find(n, want)
    for i in gen(n) do
      if i == want then return i * 2 end
    end
    return -1
  end
  local function rfind(n, want, d)
    if d == 0 then
      for i in gen(n) do
        if i == want then return i end
      end
      return 0
    end
    return rfind(n, want, d - 1) + 1
  end
  s = 0
  for i = 1, 400 do s = s + find(6, i % 8) + rfind(5, i % 7, i % 3) end
  print("close", s, closed)
end

-- a root tail call of a function outside the pure set in the continuation of a native self-call (bit 1: the stitching exit before it)
local function tgt(a) local t = { a } return t[1] * 2 end
local function rr(n, k)
  if n == 0 then return k end
  local v = rr(n - 1, k)
  if v % 3 == 0 then return tgt(v) end
  return v + 1
end
s = 0
for i = 1, 400 do s = s + rr(i % 7, i % 5) end
print("stitch", s)

-- the second operand returns one value, two values or none: the continuation head behind the call was recorded for one (its entry
-- compares the top); the operator counts its arguments, in the inlined body ("3") and in tier 1 ("#")
ops["3"] = function(a, b, c) return a + (b or 50) + (c and 1000 or 0) end
local function deep(d, leaf) if d == 0 then return leaf end return B("+", deep(d - 1, leaf), N(0)) end
acc = 0
for i = 1, 600 do
  local r = (i % 17 == 0) and { "two", 5, 7 } or (i % 19 == 0) and { "none" } or deep(i % 3, N(i % 4))
  acc = acc + eval(B((i % 5 == 0) and "#" or "3", deep(1 + i % 2, N(2)), r), env)
end
print("tops", acc)

-- the evaluator (an eager family) called for two results, for none and for all of them by a function that is not of its family
local function euser(i)
  local a, b = eval(B("+", N(i), N(1)), env)
  local c, d = eval(N(i), env)
  eval(V("x"), env)
  local t = { eval(B("*", N(i), N(2)), env) }
  return a + c + (b == nil and 0.5 or 1e9) + (d == nil and 0.25 or 1e12) + #t * 1000
end
s = 0
for i = 1, 500 do s = s + euser(i) end
print("foreign2", s)

-- section 117 (`recx` bit 4): a root at the consumer of a multiple-result sequence (`cn4(m14(n - 1))`) whose entry guard (the callee
-- identity) failed re-executed the consumer with `thread.top = ci.top`: its entry snapshot had no `top` (+exitstorm=3: 1806 for 1800)
local function cn4(...) return select("#", ...) end
local function m14(n) if n == 0 then return 0 end return cn4(m14(n - 1)) + cn4(m14(n - 1), 1, 2) + n end
local acc4 = 0
for r = 1, 400 do acc4 = acc4 + m14(r % 4) end
print("etop", acc4)
