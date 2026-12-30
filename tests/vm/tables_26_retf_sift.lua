-- a callee with its own loop that returns nothing into a loop of its caller (heapsort's `sift`): on 5.4 the one shape whose side
-- traces pop into the caller. The caller goes on with `#t` and `ipairs` of the table the callee changed.
local ck = 0
local function mix(x) ck = (ck * 31 + x + 7) % 1000000007 end
local seed = 7
local function rnd(n)
  seed = (seed * 1103515245 + 12345) % 2147483648
  return (seed >> 8) % n
end
local function heapsort(a, n)
  local function sift(lo, hi)
    local root = lo
    while true do
      local child = root * 2
      if child > hi then return end
      if child < hi and a[child] < a[child + 1] then child = child + 1 end
      if a[root] >= a[child] then return end
      a[root], a[child] = a[child], a[root]
      root = child
    end
  end
  for i = n // 2, 1, -1 do sift(i, n) end
  for i = n, 2, -1 do
    a[1], a[i] = a[i], a[1]
    sift(1, i - 1)
    mix(#a)
  end
end
for round = 1, 12 do
  local n = 200 + rnd(300)
  local a = {}
  for i = 1, n do a[i] = rnd(1000000) end
  heapsort(a, n)
  for i = 2, n do assert(a[i - 1] <= a[i]) end
  for i = n, n - rnd(n // 2), -1 do a[i] = nil end
  mix(#a)
  local s = 0
  for _, v in ipairs(a) do s = s + v end
  mix(s % 1000003)
end
print("sift", ck)
