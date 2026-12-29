-- section 129B.1 (`sidefnh`, `fnineff`, `closrec`): loops that start a function (`flatmap`'s `while true`, `filter`'s), whose function-entry
-- roots are left through a `return` from inside the loop at every call, and side traces that jump back to the function-entry head.
local function from_list(t)
  local i = 0
  return function()
    i = i + 1
    return t[i]
  end
end

local function flatmap(f, src)
  local inner
  return function()
    while true do
      if inner then
        local v = inner()
        if v ~= nil then return v end
        inner = nil
      end
      local outer = src()
      if outer == nil then return nil end
      inner = f(outer)
    end
  end
end

local function filter(pred, src)
  return function()
    while true do
      local v = src()
      if v == nil then return nil end
      if pred(v) then return v end
    end
  end
end

local function counter(n)
  local i = 0
  return function()
    if i >= n then return nil end
    i = i + 1
    return { id = i, kind = i % 4, value = (i * 7919) % 101 }
  end
end

local function alerts(r)
  local out = {}
  if r.kind == 0 and r.value > 60 then out[#out + 1] = "hot" .. r.id end
  if r.kind == 2 and r.value > 80 then out[#out + 1] = "high" .. r.id end
  if r.value == 0 then out[#out + 1] = "zero" end
  return from_list(out)
end

local total, chars = 0, 0
for _ = 1, 3 do
  for a in flatmap(alerts, counter(4000)) do
    total = total + 1
    chars = chars + #a
  end
end
print("alerts", total, chars)

local kept = 0
for _ = 1, 3 do
  for r in filter(function(r) return r.value % 3 == 0 end, counter(3000)) do
    kept = kept + r.kind
  end
end
print("filter", kept)
