-- section 151B.1 (tbardedupe): a repeated TBAR of the same (table, value) between two collector-step points is dropped; a barrier of another
-- value, or after a poll / allocation / call, is kept. Old (black) tables receive young (white) values around collections; the fresh values
-- are kept by the tables only and are also entered into a weak-valued table: a barrier that is lost lets a collection clear the weak entry
-- of a value a table still holds (the two disagree).
collectgarbage()
local WV = setmetatable({}, { __mode = "v" })
local T, T2 = {}, {}
local A = { {}, {} }           -- old after the collection
-- (reachable from _G: the collector marks them early in a cycle, while the main thread's stack is only traversed in the atomic phase)
G_T, G_T2, G_WV, G_A = T, T2, WV, A
collectgarbage()
-- same pair twice (the second barrier is a repeat), the fresh value kept only by the tables
local function same(n)
  for i = 1, n do
    local B = { i }
    T[5] = B
    T2[5] = B
    WV[1] = B
  end
end
-- a non-white value first, a fresh one second: the second barrier is not covered by the first
local function pair(n)
  for i = 1, n do
    local B = { i }
    T[1] = A[i % 2 + 1]
    T[2] = B
    WV[2] = B
  end
end
-- two tables, the values stored in interleaved order
local function two(n)
  for i = 1, n do
    local B = { i }
    T[1] = A[i % 2 + 1]
    T2[1] = B
    T[6] = B
    T2[2] = A[i % 2 + 1]
    T2[6] = B
    WV[3] = B
  end
end
-- loop-invariant pair across the poll of every iteration: a step may run at the poll, then the local value dies
local function inv(n)
  local V = { n }
  for _ = 1, n do
    T[3] = V
    T[4] = V
    WV[4] = V
  end
  V = nil
end
local function check(what)
  for _ = 1, 20 do collectgarbage("step", 0) end
  assert(T[5] == WV[1] and T2[5] == WV[1], what)
  assert(T[2] == WV[2], what)
  assert(T2[1] == WV[3] and T[6] == WV[3] and T2[6] == WV[3], what)
  assert(T[3] == WV[4] and T[4] == WV[4], what)
end
same(1); pair(1); two(1); inv(1)
for r = 1, 8 do
  for n = 60, 200 do
    same(n); check("same")
    pair(n); check("pair")
    two(n); check("two")
  end
  for n = 1, 60 do inv(n); check("inv") end
end
collectgarbage()
check("end")
print(T[3][1], T[4][1], T[5][1], T2[5][1])
