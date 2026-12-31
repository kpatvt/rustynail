//! N1 programs (docs/JIT_TRACE.md section 41): the trace loop-body diet. Constant index offsets folded into the `ALOAD` / `ASTORE` displacement
//! (`ixfuse`), the negated element index carried as a second induction variable (`nidx`), the counted-loop back-edge that updates the index and
//! the count and tests the count in one branch (`cloop`). Each program prints values that expose a wrong displacement (another element's
//! value), an off-by-one count (one iteration too many or too few after an exit), a stale index after an exit and an overflowing index.

use super::progs::Prog;

pub const N1_PROGS: &[Prog] = &[
    Prog {
        name: "n1_offsets",
        small: false,
        src: r#"
-- constant offsets of both signs in loads and stores of one loop, int and float elements, edges of the array
local function f(t, n)
  local s = 0
  for i = 4, n - 3 do
    s = s + t[i - 3] + t[i + 3] * 2 + t[i - 1] * 3 + t[i + 1] * 5 + t[i]
    t[i + 2] = t[i - 2] + 1
  end
  return s
end
local function mk(n, k)
  local t = {}
  for i = 1, n do t[i] = i * k end
  return t
end
local out = {}
for r = 1, 40 do f(mk(30, 1), 30) end
for r = 1, 3 do
  local t = mk(30, r)
  out[#out + 1] = f(t, 30)
  out[#out + 1] = table.concat(t, ",")
end
-- floats
for r = 1, 3 do
  local t = mk(30, 0.5 * r)
  out[#out + 1] = f(t, 30)
  out[#out + 1] = table.concat(t, ",")
end
-- the loop reads one element past the array: nil arithmetic (error), at the first, a middle and the last iteration
for _, n in ipairs { 31, 32, 33, 34, 36 } do
  local t = mk(30, 1)
  out[#out + 1] = tostring(pcall(f, t, n)) .. n
  out[#out + 1] = table.concat(t, ",")
end
-- holes at the offsets
for hole = 1, 30, 4 do
  local t = mk(30, 1)
  t[hole] = nil
  local ok, e = pcall(f, t, 30)
  out[#out + 1] = tostring(ok) .. (ok and e or "err")
end
-- a type change at an offset element (a string, a float among integers)
local t = mk(30, 1)
t[20] = 2.5
out[#out + 1] = f(t, 30)
t[20] = "7"
out[#out + 1] = f(t, 30)
t[20] = {}
out[#out + 1] = tostring((pcall(f, t, 30)))
print(table.concat(out, " "))
"#,
    },
    Prog {
        name: "n1_steps",
        small: false,
        src: r#"
-- positive, negative and large steps with offsets, loops that run once or not at all, a count that is not a multiple of the step
local function up(t, a, b, st)
  local s = 0
  for i = a, b, st do s = s + (t[i + 1] or 0) * 3 + (t[i - 1] or 0) end
  return s
end
local function dn(t, a, b)
  local s = 0
  for i = a, b, -2 do s = s + t[i - 1] + t[i + 1] * 2 end
  return s
end
local function dn1(t, a, b)
  local s = 0
  for i = a, b, -1 do s = s + t[i + 2] - t[i - 2] end
  return s
end
local function big(t, a, b)
  local s = 0
  for i = a, b, 1000 do s = s + t[i + 1] end
  return s
end
local function st3(t, a, b)
  local s = 0
  for i = a, b, 3 do s = s + t[i] + t[i + 3] end
  return s
end
local t = {}
for i = 1, 60 do t[i] = i end
local out = {}
for r = 1, 40 do
  up(t, 2, 58, 1); dn(t, 59, 2); dn1(t, 58, 3); st3(t, 1, 54); big(t, 1, 50)
end
for _, a in ipairs { 1, 2, 5, 30 } do
  for _, b in ipairs { 1, 2, 3, 29, 30, 59, 60 } do
    out[#out + 1] = up(t, a, b, 1)
    out[#out + 1] = up(t, a, b, 7)
    out[#out + 1] = tostring((pcall(dn, t, b, a)))
    out[#out + 1] = tostring((pcall(dn1, t, b, a)))
    out[#out + 1] = tostring((pcall(st3, t, a, b)))
  end
end
out[#out + 1] = big(t, 1, 1)
out[#out + 1] = big(t, 59, 59)
out[#out + 1] = tostring((pcall(big, t, 1, 2000)))
out[#out + 1] = dn(t, 59, 2)
out[#out + 1] = dn1(t, 58, 3)
out[#out + 1] = st3(t, 1, 54)
print(table.concat(out, " "))
"#,
    },
    Prog {
        name: "n1_limits",
        small: false,
        src: r#"
-- loop counts and indices at the limits of the integers: the index or the limit wraps in a naive implementation
local function around(t, a, b)
  local s, n = 0, 0
  for i = a, b do
    n = n + 1
    local v = t[i + 1]
    if v then s = s + v end
    if n > 40 then break end
  end
  return s, n
end
local function down(t, a, b)
  local s, n = 0, 0
  for i = a, b, -1 do
    n = n + 1
    local v = t[i - 1]
    if v then s = s + v end
    if n > 40 then break end
  end
  return s, n
end
local function stepbig(a, b, st)
  local n = 0
  for i = a, b, st do n = n + 1 end
  return n
end
local t = {}
for i = 1, 50 do t[i] = i end
local out = {}
local mx, mn = math.maxinteger, math.mininteger
for r = 1, 40 do around(t, 1, 40); down(t, 40, 1); stepbig(1, 50, 1) end
local function show(...) out[#out + 1] = table.concat({ ... }, ":") end
show(around(t, mx - 3, mx))
show(around(t, mx - 41, mx))
show(around(t, mn, mn + 3))
show(around(t, -3, 3))
show(around(t, -1, 45))
show(around(t, 0, 0))
show(down(t, mn + 3, mn))
show(down(t, mx, mx - 3))
show(down(t, 3, -3))
show(down(t, 45, -1))
show(stepbig(mx - 5, mx, 1), stepbig(mx - 5, mx, 2), stepbig(mx - 5, mx, 5), stepbig(mx - 5, mx, 6), stepbig(mx - 5, mx, mx))
show(stepbig(mn, mn + 5, 1), stepbig(mn + 5, mn, -1), stepbig(mn + 5, mn, -5), stepbig(mn + 5, mn, -6), stepbig(1, 0, 1), stepbig(0, 1, -1))
show(stepbig(mn, mx, mx), stepbig(mx, mn, mn + 1), stepbig(-1, 1, 1))
-- a float limit and a string limit (the integer loop clips the limit)
local function fl(t, b)
  local s = 0
  for i = 1, b do s = s + (t[i - 1] or 0) + (t[i + 1] or 0) end
  return s
end
for r = 1, 40 do fl(t, 40.9) end
show(fl(t, 40.9), fl(t, 3.5), fl(t, 0.5), fl(t, -1e100), fl(t, "12"))
print(table.concat(out, " "))
"#,
    },
    Prog {
        name: "n1_exits",
        small: false,
        src: r#"
-- exits in the middle of an iteration and after the last one: the interpreter must continue with the right index and count (a loop that
-- runs a different number of iterations after the exit gives another sum), nested loops, early break, an index used after the loop
local function mid(t, n, flip)
  local s = 0
  for i = 2, n do
    local a = t[i - 1]
    if flip and i == flip then a = a .. "x" end
    s = s + #tostring(a) + t[i + 1 - 1]
  end
  return s
end
local function nest(m, n)
  local s = 0
  for i = 1, n do
    local row = m[i]
    for j = 1, n do s = s + row[j] * (i - j) + m[j][i] end
  end
  return s
end
local function brk(t, n, at)
  local s, last = 0, 0
  for i = 1, n do
    s = s + t[i + 1]
    last = i
    if i == at then break end
  end
  return s, last
end
local t = {}
for i = 1, 40 do t[i] = i end
local m = {}
for i = 1, 12 do m[i] = {} for j = 1, 12 do m[i][j] = i * 100 + j end end
local out = {}
for r = 1, 40 do mid(t, 39); nest(m, 12); brk(t, 39, 0) end
for _, flip in ipairs { 2, 3, 20, 39, false } do out[#out + 1] = mid(t, 39, flip) end
for _, at in ipairs { 0, 1, 2, 19, 38, 39 } do out[#out + 1] = table.concat({ brk(t, 39, at) }, ":") end
out[#out + 1] = nest(m, 12)
m[7][7] = "z"
out[#out + 1] = tostring((pcall(nest, m, 12)))
m[7][7] = 1.5
out[#out + 1] = nest(m, 12)
m[7] = nil
out[#out + 1] = tostring((pcall(nest, m, 12)))
print(table.concat(out, " "))
"#,
    },
    Prog {
        name: "n1_matrix",
        small: false,
        src: r#"
-- the inner loops of a matrix product and a vector update: two induction-indexed accesses in one body (shared negated index), floats and ints
local function mul(a, b, c, n)
  for i = 1, n do
    local ai, ci = a[i], c[i]
    for j = 1, n do
      local s = 0.0
      for k = 1, n do s = s + ai[k] * b[k][j] end
      ci[j] = s
    end
  end
end
local function mk(n, f)
  local m = {}
  for i = 1, n do
    m[i] = {}
    for j = 1, n do m[i][j] = f(i, j) end
  end
  return m
end
local n = 9
local a = mk(n, function(i, j) return (i + j) % 5 + 0.5 end)
local b = mk(n, function(i, j) return (i * j) % 7 - 2 end)
local c = mk(n, function() return 0 end)
for r = 1, 30 do mul(a, b, c, n) end
local out = {}
for i = 1, n do out[#out + 1] = table.concat(c[i], ",") end
-- a shorter matrix than n: the access past the end
local ok = pcall(mul, a, b, c, n + 1)
out[#out + 1] = tostring(ok)
b[5][3] = nil
out[#out + 1] = tostring((pcall(mul, a, b, c, n)))
b[5][3] = 3
b[4] = {}
out[#out + 1] = tostring((pcall(mul, a, b, c, n)))
print(table.concat(out, "\n"))
"#,
    },
    Prog {
        name: "n1_fill",
        small: false,
        src: r#"
-- stores through an offset index: fills, shifts (overlapping reads and writes), and a grow-by-one loop
local function shift(t, n)
  for i = 1, n - 1 do t[i] = t[i + 1] end
  t[n] = 0
end
local function shiftr(t, n)
  for i = n, 2, -1 do t[i] = t[i - 1] end
  t[1] = 0
end
local function fill(t, n)
  for i = 0, n - 1 do t[i + 1] = i * 2 end
end
local function grow(t, n)
  for i = 1, n do t[#t + 1] = i end
end
local function mixed(t, n)
  for i = 1, n do t[i + 2] = i % 2 == 0 and i or i + 0.5 end
end
local t = {}
for i = 1, 30 do t[i] = i end
for r = 1, 40 do shift(t, 30); shiftr(t, 30); fill(t, 30); mixed(t, 28) end
local out = {}
fill(t, 30); shift(t, 30); out[#out + 1] = table.concat(t, ",")
fill(t, 30); shiftr(t, 30); out[#out + 1] = table.concat(t, ",")
mixed(t, 28); out[#out + 1] = table.concat(t, ",")
local g = {}
for r = 1, 40 do g = {} grow(g, 20) end
out[#out + 1] = table.concat(g, ",")
fill(g, 25); out[#out + 1] = table.concat(g, ",")
mixed(g, 30); out[#out + 1] = table.concat(g, ",")
print(table.concat(out, "\n"))
"#,
    },
    Prog {
        name: "n1_negidx",
        small: false,
        src: r#"
-- the program's own negations of the induction variable next to an array access of it (a CSE of `-i` with the carried negated index would freeze it
-- at the pre-roll's value), bitwise not, `0 - i`, a negated index into the array, float mixes
local function f(n, t)
  local c, d = 0, 0.0
  for i = 1, n do
    local v = t[i]
    c = c + (-i) % 7 + (~i) % 5 + (0 - i) % 3 + v
    d = d + ((-i) % 3.5) + (i % 2.0)
    if t[i + 1] then c = c + t[i + 1] end
  end
  return c, d
end
local function g(n, t)
  local c = 0
  for i = n, 1, -1 do c = c + t[i] * (-i) + t[-i + n + 1] end
  return c
end
local t = {}
for i = 1, 60 do t[i] = i % 11 end
local out = {}
for r = 1, 40 do f(50, t); g(50, t) end
out[#out + 1] = table.concat({ f(50, t) }, ":")
out[#out + 1] = table.concat({ f(59, t) }, ":")
out[#out + 1] = tostring(g(50, t))
out[#out + 1] = tostring(g(60, t))
print(table.concat(out, " "))
"#,
    },
    Prog {
        name: "g154_float_exits",
        small: false,
        src: r#"
-- section 154G (`ivreduce`): counted loops over float arrays whose loop variable is only read by the exits: the exit restores it as 0 - ne. Guard failures in the
-- middle of an iteration (a hole, an integer among the floats, a string), a real NaN element (the tag check of the cold path), `break` with the loop variable
-- copied out, exits at the first and the last iteration, and the loop variable seen from a side trace.
local function sum(t, n)
  local a = 0.0
  for j = 1, n do a = a + t[j] * 0.5 end
  return a
end
local function find(t, n, lim)
  local a, at = 0.0, -1
  for j = 1, n do
    local v = t[j]
    if v > lim then at = j; break end
    a = a + v
  end
  return a, at
end
local function lastj(t, n)
  local seen = 0
  local a = 0.0
  for j = 1, n do
    a = a + t[j + 1] * 2.0
    seen = j
  end
  return a, seen
end
local function down(t, n)
  local a = 0.0
  for j = n, 1, -1 do a = a + t[j - 0] * 1.5 end
  return a
end
local function step2(t, n)
  local a = 0.0
  for j = 1, n, 2 do a = a + t[j] end
  return a
end
local function mk(n)
  local t = {}
  for i = 1, n do t[i] = i + 0.25 end
  return t
end
local out = {}
local t = mk(40)
for r = 1, 60 do sum(t, 40); find(t, 40, 1e9); lastj(t, 39); down(t, 40); step2(t, 40) end
out[#out + 1] = tostring(sum(t, 40))
out[#out + 1] = table.concat({ find(t, 40, 30.0) }, ":")
out[#out + 1] = table.concat({ find(t, 40, 1e9) }, ":")
out[#out + 1] = table.concat({ lastj(t, 39) }, ":")
out[#out + 1] = tostring(down(t, 40))
out[#out + 1] = tostring(step2(t, 40))
-- empty and one-iteration loops
out[#out + 1] = tostring(sum(t, 0)) .. tostring(sum(t, 1)) .. tostring(sum(t, -5))
-- a hole at every position: the error exit with the loop variable (the message has no j; the partial sum and `seen` do)
for hole = 1, 40, 3 do
  local u = mk(40)
  u[hole] = nil
  local ok, e = pcall(sum, u, 40)
  out[#out + 1] = tostring(ok) .. (ok and tostring(e) or "err")
  local ok2, a2, s2 = pcall(lastj, u, 39)
  out[#out + 1] = tostring(ok2) .. (ok2 and (tostring(a2) .. ":" .. tostring(s2)) or "err")
end
-- an integer, a string, a table among the floats
for _, bad in ipairs { 7, "9", true } do
  for pos = 1, 40, 13 do
    local u = mk(40)
    u[pos] = bad
    local ok, e = pcall(sum, u, 40)
    out[#out + 1] = tostring(ok) .. (ok and tostring(e) or "err")
    local okf, fa, fb = pcall(find, u, 40, 1e9)
    out[#out + 1] = tostring(okf) .. ":" .. tostring(fa) .. ":" .. tostring(fb)
  end
end
-- real NaN elements (the NaN check of the load falls to the tag compare and carries on)
local nan = 0 / 0
local u = mk(40)
u[5] = nan; u[40] = nan; u[1] = nan
out[#out + 1] = tostring(sum(u, 40))
out[#out + 1] = table.concat({ find(u, 40, 20.0) }, ":")
-- the array shorter than the loop: the access past the end
for _, n in ipairs { 41, 42, 45 } do
  local ok, e = pcall(sum, mk(40), n)
  out[#out + 1] = tostring(ok) .. n
end
print(table.concat(out, "\n"))
"#,
    },
    Prog {
        name: "g154_iv_loops",
        small: false,
        src: r#"
-- section 154G: the loop variable of counted loops with every kind of limit and step (the trip count is computed up front: no overflow), an array read
-- through it, a copy of it in the body used after an exit, and the nested loop whose inner variable is read by the outer one.
local function mk(n, v)
  local t = {}
  for i = 1, n do t[i] = v + i end
  return t
end
local out = {}
local function run(lo, hi, st, t)
  local a, last, cnt = 0.0, nil, 0
  for j = lo, hi, st do
    cnt = cnt + 1
    last = j
    local k = j - lo
    if k >= 0 and k < #t then a = a + t[k + 1] * 0.5 end
  end
  return a, last, cnt
end
local t = mk(30, 0.5)
for r = 1, 50 do run(1, 30, 1, t); run(30, 1, -1, t); run(1, 30, 2, t) end
local cases = {
  { 1, 30, 1 }, { 30, 1, -1 }, { 1, 30, 2 }, { 30, 1, -3 }, { 5, 4, 1 }, { 5, 5, 1 }, { 5, 5, -1 }, { 1, 0, 1 }, { -3, 3, 1 }, { 3, -3, -2 },
  { math.maxinteger - 3, math.maxinteger, 1 }, { math.mininteger, math.mininteger + 3, 1 },
  { math.mininteger + 3, math.mininteger, -1 }, { math.maxinteger, math.maxinteger - 3, -1 },
  { 1, math.maxinteger, math.maxinteger }, { 0, 10, 4 }, { 1, 3.5, 1 }, { 1.0, 3, 1 },
}
for _, c in ipairs(cases) do
  local ok, a, last, cnt = pcall(run, c[1], c[2], c[3], t)
  out[#out + 1] = tostring(ok) .. ":" .. tostring(a) .. ":" .. tostring(last) .. ":" .. tostring(cnt)
end
-- nested: the inner loop variable and the array through both
local function nest(m, n)
  local a = 0.0
  local seen = 0
  for i = 1, m do
    local row = m % 2 == 0 and mk(n, i) or mk(n, -i)
    local s = 0.0
    for j = 1, n do
      s = s + row[j] * 0.5
      seen = seen + j
    end
    a = a + s
  end
  return a, seen
end
for r = 1, 30 do nest(6, 20) end
out[#out + 1] = table.concat({ nest(6, 20) }, ":")
out[#out + 1] = table.concat({ nest(7, 3) }, ":")
-- an exit through `error` in the middle with the variable in the message
local function boom(t, at)
  local a = 0.0
  for j = 1, #t do
    if j == at then error("at " .. j) end
    a = a + t[j] * 2.0
  end
  return a
end
for r = 1, 40 do boom(t, 0) end
for _, at in ipairs { 1, 2, 17, 29, 30 } do out[#out + 1] = select(2, pcall(boom, t, at)) end
print(table.concat(out, "\n"))
"#,
    },
    Prog {
        name: "g154_nan_loop",
        small: false,
        src: r#"
-- section 154G: a float array of real NaNs: every load takes the cold NaN path (the tag compare at an index rebuilt from the negated one) and carries on
-- (the path is taken by NaNs whose high half is all ones, the half of the empty-slot pattern: `0 / 0` no longer is one)
local nan = string.unpack("<d", "\1\0\0\0\255\255\255\255")
local t = {}
for i = 1, 40 do t[i] = nan end
t[1] = 1.5
local function f(t, n)
  local a = 0.0
  for j = 1, n do a = a + t[j] end
  return a
end
local c = 0
for r = 1, 400 do if f(t, 40) ~= f(t, 40) then c = c + 1 end end
-- (a table constructor: the array part has exactly the constructor's slots, the nils behind the NaNs are empty slots of the same float array: a cold
-- path that reads the tag of the next element sees nil there)
local u = { 1.5, nan, nan, nan, nil, nil, nil, nil }
local d = 0
for r = 1, 400 do if f(u, 4) ~= f(u, 4) then d = d + 1 end end
print(c, d, f(t, 1), f(t, 40) ~= f(t, 40), f(u, 4) ~= f(u, 4))
"#,
    },
    Prog {
        name: "g154_phi_read",
        small: false,
        src: r#"
-- section 154G: a float-array read loop: the loop variable has no register with `ivreduce` (the trace has one PHI fewer)
local t = {}
for i = 1, 50 do t[i] = i * 0.5 end
local function f(t, m)
  local a = 0.0
  for j = 1, m do a = a + t[j] * 0.5 end
  return a
end
local s = 0.0
for r = 1, 300 do s = s + f(t, 50) end
print(s)
"#,
    },
    Prog {
        name: "g154_phi_store",
        small: false,
        src: r#"
-- section 154G: a store through the loop variable keeps its register (the load is forwarded from the previous store, the negated index would be an
-- extra induction value): the same trace with and without `ivreduce`
local t = {}
for i = 1, 100 do t[i] = 0.0 end
local function run(t, n, c, x)
  for i = 2, n do t[i] = t[i - 1] * c + x end
end
local total = 0.0
for r = 1, 300 do
  t[1] = r * 0.25
  run(t, 100, 0.999, 0.5)
  total = total + t[100]
end
print(string.format("%.6f", total))
"#,
    },
    Prog {
        name: "g154_aidx_inv",
        small: false,
        src: r#"
-- section 154G stage 2: the inner loop of a matrix product: the column index j is invariant (its complement is hoisted with `ivreduce2`), the row index
-- k is the induction variable; results against the interpreter, with holes and a short row
local n = 12
local function mk(f)
  local m = {}
  for i = 1, n do
    m[i] = {}
    for j = 1, n do m[i][j] = f(i, j) end
  end
  return m
end
local a = mk(function(i, j) return (i + j) % 5 + 0.5 end)
local b = mk(function(i, j) return (i * j) % 7 - 2.25 end)
local function cell(ai, b, j, n)
  local s = 0.0
  for k = 1, n do s = s + ai[k] * b[k][j] end
  return s
end
local out = {}
for r = 1, 30 do for i = 1, n do for j = 1, n do cell(a[i], b, j, n) end end end
for i = 1, n do
  local row = {}
  for j = 1, n do row[j] = cell(a[i], b, j, n) end
  out[#out + 1] = table.concat(row, ",")
end
b[5][3] = nil
out[#out + 1] = tostring((pcall(cell, a[2], b, 3, n)))
b[5][3] = 1.5
b[4] = {}
out[#out + 1] = tostring((pcall(cell, a[2], b, 3, n)))
print(table.concat(out, "\n"))
"#,
    },
    Prog {
        name: "g154_aidx_single",
        small: false,
        src: r#"
-- section 154G stage 2: an index made in the body and used by one access (a complement of it would cost what the access's `mov; neg` does)
local t = {}
for i = 1, 40 do t[i] = i * 0.5 end
local function f(t, n)
  local s = 0.0
  for i = 1, n do s = s + t[(i * 3) % 7 + 1] end
  return s
end
for r = 1, 200 do f(t, 40) end
print(f(t, 40), f(t, 3))
"#,
    },
    Prog {
        name: "i157_sub_cache",
        small: false,
        src: r#"
-- section 157K (`internfast`): short results of `string.sub` (2..8 bytes, the front cache of the string table) found again and again, used as keys
-- and compared by identity; strings with embedded zeros that differ only in length or in a middle byte; dead entries after a collection
local src = ("acgtacgtgcatgcat"):rep(4)
local counts = {}
local function frame(k)
  for i = 1, #src - k + 1 do
    local p = src:sub(i, i + k - 1)
    counts[p] = (counts[p] or 0) + 1
  end
end
for r = 1, 30 do for k = 2, 8 do frame(k) end end
local keys = {}
for k in pairs(counts) do keys[#keys + 1] = k end
table.sort(keys)
local h = 0
for _, k in ipairs(keys) do h = (h * 31 + #k * 7 + counts[k] + k:byte(1) + k:byte(#k)) % 1000003 end
print(#keys, h)
-- identity and equality through different creation paths
local bad = 0
for r = 1, 200 do
  local a = src:sub(r % 9 + 1, r % 9 + 4)
  local b = src:sub(r % 9 + 1, r % 9 + 3) .. src:sub(r % 9 + 4, r % 9 + 4)
  local c = string.char(a:byte(1, -1))
  if a ~= b or not rawequal(a, c) or counts[a] ~= counts[b] then bad = bad + 1 end
end
print(bad)
-- embedded zeros: same key words, other length or other middle byte
local z = "a\0b\0b\0c\0"
local zs = {}
for r = 1, 100 do
  for i = 1, 5 do
    local x, y = z:sub(i, i + 1), z:sub(i, i + 2)
    zs[#zs + 1] = #x * 10 + #y
    if x == y or #x == #y then bad = bad + 1000 end
    if x ~= string.char(z:byte(i, i + 1)) or y ~= string.char(z:byte(i, i + 2)) then bad = bad + 100000 end
  end
end
print(bad, #zs)
-- the pieces die and are created again at other addresses
local acc = 0
for r = 1, 40 do
  local tail = "wxyzuvts"
  local s2 = "q" .. (r * 7919 % 1013) .. tail
  for k = 2, 8 do
    local p, q = s2:sub(1, k), s2:sub(1, k)
    if not rawequal(p, q) or #p ~= k then bad = bad + 10000000 end
    acc = acc + #p + p:byte(k)
  end
  if r % 4 == 0 then collectgarbage() end
end
print(bad, acc)
"#,
    },
];
