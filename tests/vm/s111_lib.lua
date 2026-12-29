-- Section 111A-L: the fused long-string `==` (`streqx`), the hoisted budget in loops with barrier / string-compare call sites (`bhcall`), dead
-- collectable temporaries restored as nil (`prunenil`) and `string.lower` / `string.upper` of a short string already in that case (`caseid`).
local out = {}
local function put(...) out[#out + 1] = table.concat({ ... }, " ") end

local P = "the quick brown fox jumps over the lazy dog number "
local K = 96

-- 1. the benchmark's shape: two arrays of long strings, unequal pairs of equal and of different lengths
do
  local SL, SLR = {}, {}
  for k = 1, K do SL[k] = P .. k end
  for k = 1, K do SLR[k] = SL[k % K + 1] end
  local acc = 0
  for o = 1, 6 do
    for k = 1, K do
      if SL[k] == SLR[k] then acc = acc + 1 end
    end
  end
  put("ne", acc)
end

-- 2. recorded unequal, later the same objects, later equal contents in other objects
do
  local A, B = {}, {}
  for k = 1, K do A[k] = P .. k; B[k] = P .. (k + 1000) end
  local acc = 0
  for o = 1, 9 do
    if o == 4 then for k = 1, K, 3 do B[k] = A[k] end end
    if o == 7 then for k = 2, K, 3 do B[k] = P .. tostring(k) end end
    for k = 1, K do
      if A[k] == B[k] then acc = acc + 1 end
    end
  end
  put("ne-then-eq", acc)
end

-- 3. recorded equal (other objects with the same bytes), later different lengths, different tails, a difference in the middle only
do
  local A, B = {}, {}
  for k = 1, K do A[k] = P .. k; B[k] = P .. tostring(k) end
  local acc, nacc = 0, 0
  for o = 1, 12 do
    if o == 4 then for k = 1, K, 4 do B[k] = P .. k .. "x" end end
    if o == 6 then for k = 2, K, 4 do B[k] = P .. (k + 100) end end
    if o == 8 then
      for k = 3, K, 4 do
        B[k] = "the quick brown fox jumps OVER the lazy dog number " .. k
      end
    end
    if o == 10 then for k = 1, K do B[k] = A[k] end end
    for k = 1, K do
      if A[k] == B[k] then acc = acc + 1 else nacc = nacc + 1 end
    end
  end
  put("eq-then-ne", acc, nacc)
end

-- 4. `~=`, long strings made by the library (buffers of `table.concat` / `string.rep`), a long string against a short one
do
  local A, B, C = {}, {}, {}
  for k = 1, K do
    A[k] = string.rep("ab", 30) .. k
    B[k] = table.concat({ string.rep("ab", 30), k })
    C[k] = (k % 5 == 0) and "short" or (string.rep("ab", 30) .. (k + 1))
  end
  local e1, e2, e3 = 0, 0, 0
  for o = 1, 5 do
    for k = 1, K do
      if A[k] ~= B[k] then e1 = e1 + 1 end
      if A[k] == C[k] then e2 = e2 + 1 end
      if B[k] ~= C[k] then e3 = e3 + 1 end
    end
  end
  put("mixed", e1, e2, e3)
end

-- 5. the compare inside a function with more live values around it (registers are short: the result register is an operand's)
do
  local function cnt(A, B, n, w)
    local a, b, c, d = 0, 1, 2, 3
    for k = 1, n do
      local x, y = A[k], B[k]
      if x == y then a = a + w else b = b + k end
      c = c + #x
      d = d + #y
    end
    return a + b + c + d
  end
  local A, B = {}, {}
  for k = 1, K do A[k] = P .. k; B[k] = (k % 7 == 0) and A[k] or (P .. (k * 3)) end
  local s = 0
  for o = 1, 8 do s = s + cnt(A, B, K, o) end
  put("fn", s)
end

-- 6. a loop that stores strings into a table (a barrier call site) and one that only compares: the budget is hoisted
do
  local S, ring = {}, {}
  for k = 1, K do S[k] = P .. k end
  local acc = 0
  for o = 1, 8 do
    for k = 1, K do
      local r = S[k]
      ring[k] = r
      acc = acc + #r
    end
  end
  collectgarbage()
  for o = 1, 4 do
    for k = 1, K do
      ring[K + 1 - k] = S[k]
      acc = acc + #ring[k]
    end
  end
  put("ring", acc)
end

-- 7. dead temporaries holding strings and tables at the loop head; exits in the middle of the loop keep the live ones
do
  local T, U = {}, {}
  for k = 1, K do T[k] = { k, P .. k }; U[k] = { k, (k % 9 == 0) and (P .. k) or (P .. (k + 1)) } end
  local acc = 0
  for o = 1, 8 do
    for k = 1, K do
      if T[k][2] == U[k][2] then acc = acc + T[k][1] end
      if #T[k][2] > 54 then acc = acc + 1 end
    end
  end
  put("temps", acc)
  local words = {}
  for k = 1, K do words[k] = "w" .. (k % 13) end
  local n = 0
  for o = 1, 6 do
    for k = 2, K do
      if words[k] .. "x" == words[k - 1] .. "x" then n = n + 1 end
      if (words[k] .. words[k - 1]):len() > 4 then n = n + 2 end
    end
  end
  put("concat-temps", n)
end

-- 8. lower / upper: already in that case, mixed, digits and punctuation, long strings, numbers
do
  local W = { "north", "Look", "TAKE the lamp", "go south", "x", "", "MiXeD 42 !", "ALLCAPS", "123 + 4", string.rep("Ab", 30),
    string.rep("ab", 30), string.rep("AB", 30), "\0a\255B", "été" }
  local l, u, same = 0, 0, 0
  for o = 1, 40 do
    for i = 1, #W do
      local w = W[i]
      local a, b = w:lower(), w:upper()
      if a == w then same = same + 1 end
      if b == w then same = same + 2 end
      l = l + #a + (a:byte(1) or 0)
      u = u + #b + (b:byte(1) or 0)
    end
  end
  put("case", l, u, same, ("Look"):lower(), ("look"):upper(), string.lower(12), string.upper(1.5))
  local t = {}
  for o = 1, 80 do
    local s = ((o % 3 == 0) and "Go " or "go ") .. "north"
    t[s:lower()] = (t[s:lower()] or 0) + 1
    t[s:upper()] = (t[s:upper()] or 0) + 1
  end
  put("case-keys", t["go north"], t["GO NORTH"], tostring(t["Go north"]))
end

for i = 1, #out do print(out[i]) end
