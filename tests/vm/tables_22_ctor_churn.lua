-- Small constructors in hot loops (`{}`, hash-only, array-only, setmetatable), then growth past the born sizes and removal,
-- with the collector running in both modes. (The 5.4 build allocates the table header and its hash part in one block and
-- inlines the allocation in traces: a mistake there shows as a wrong value, a lost key or a crash.)
local setmetatable, type = setmetatable, type
local mt = { __index = { kind = "p" } }
local function churn(mode)
  collectgarbage(mode)
  local ring, sum, nk = {}, 0, 0
  for i = 1, 60000 do
    local h1 = { x = i }
    local h2 = { x = i, y = i + 1 }
    local h4 = { a = 1, b = 2, c = 3, d = i }
    local e = {}
    local a1, a2, a3 = { i }, { i, i + 1 }, { i, i, i }
    local p = setmetatable({ x = i }, mt)
    sum = sum + h1.x + h2.y + h4.d + a1[1] + a2[2] + a3[3] + p.x + #a1 + #a2 + #a3 + #p.kind
    if i % 7 == 0 then
      -- the hash part moves out of the block, or an array part appears beside it
      h1.y, h1.z, h1.w = 1, 2, 3
      h2[1], h2[2] = h2.x, h2.y
      h4.e = i
      e.k = i
      a2[#a2 + 1] = i
      a1.name = "n" .. (i % 10)
      ring[i % 97 + 1] = { h1, h2, h4, e, a1, a2, p }
    end
    if i % 13 == 0 then
      local r = ring[i % 97 + 1]
      if r then
        sum = sum + r[1].x + r[1].w + r[2][2] + r[3].e + r[4].k + r[6][3] + r[7].x
        for _ in pairs(r[1]) do nk = nk + 1 end
        for _ in pairs(r[5]) do nk = nk + 1 end
        r[1].x, r[1].y, r[1].z, r[1].w = nil, nil, nil, nil
        r[1].q = 1
        r[1].x, r[1].w = i, 0
      end
    end
    if i % 4000 == 0 then collectgarbage("step") end
  end
  collectgarbage()
  for j = 1, 97 do
    local r = ring[j]
    if r then sum = sum + r[1].x + r[3].a + r[6][1] + #r[5] end
  end
  return sum, nk
end
print(churn("incremental"))
print(churn("generational"))
print(churn("incremental"))
