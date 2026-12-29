-- Section 111B-R (`tlpred`): side recordings that start at the same code position and run into the length limit.
-- `step` has a rare branch whose body is far longer than a side trace may be; it is called from several loops, so
-- the side exit at that branch exists in several traces. With `tlpred` the first failed recording predicts the others.
local body = {}
for k = 1, 700 do
  body[#body + 1] = "x = x * 3 + i"
end
local step = load([[
  return function(i, x)
    if i % 97 == 0 then
      ]] .. table.concat(body, "\n      ") .. [[

      x = x % 1000003
    end
    return x + i
  end
]])()

local function run_a(n, s)
  for i = 1, n do
    s = step(i, s)
  end
  return s
end

local function run_b(n, s)
  for i = 1, n do
    s = step(i, s) + 1
  end
  return s
end

local function run_c(n, s)
  local t = 0
  for i = 1, n do
    s = step(i, s)
    t = t + (s & 7)
  end
  return s + t
end

local s = 1
for round = 1, 3 do
  s = run_a(6000, s) % 1000003
  s = run_b(6000, s) % 1000003
  s = run_c(6000, s) % 1000003
  print(round, s)
end
