-- Finalizers, weak tables and ephemerons in generational mode with allocation between them (young collections of any schedule):
-- only what a full collection guarantees is printed. The second round sets `minormul` explicitly (the reference's pacing).
for round = 1, 2 do
  if round == 1 then collectgarbage("generational") else collectgarbage("generational", 20, 100) end
  local finalized, order = 0, {}
  local weakv = setmetatable({}, { __mode = "v" })
  local weakk = setmetatable({}, { __mode = "k" })
  local both = setmetatable({}, { __mode = "kv" })
  local keep = {}
  local old = {}
  collectgarbage() -- `old` and the weak tables are old from here on
  for i = 1, 40000 do
    local k = { i }
    local v = { i * 2 }
    weakk[k] = v
    weakv[i] = v
    both[k] = v
    if i % 1000 == 0 then
      keep[#keep + 1] = k
      old[#old + 1] = v -- young objects referenced by an old table (barrier)
      setmetatable({ n = i }, { __gc = function(o) finalized = finalized + 1; order[#order + 1] = o.n end })
    end
    if i % 7 == 0 then local garbage = { string.rep("x", 100) .. i, {}, {} } end
  end
  collectgarbage()
  collectgarbage()
  local nk, nv, nb = 0, 0, 0
  for k, v in pairs(weakk) do nk = nk + 1; assert(v[1] == k[1] * 2) end
  for i, v in pairs(weakv) do nv = nv + 1; assert(v[1] == i * 2) end
  for _ in pairs(both) do nb = nb + 1 end
  local sum = 0
  for i = 1, #old do sum = sum + old[i][1] + keep[i][1] end
  table.sort(order)
  -- (`v` of the last iterations may still be on the stack: print the counts within a slack of 2)
  print(round, nk >= #keep and nk <= #keep + 2, nv >= #old and nv <= #old + 2, nb >= #keep and nb <= #keep + 2, sum,
    finalized, order[1], order[#order])
  collectgarbage("incremental")
end
