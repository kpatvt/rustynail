-- Section 104.2 (`tickjit`): a loop that stays in the interpreter (a count hook is set: compiled code is not entered), so every sampling tick fires
-- at its back-edge; the results must not depend on the sampling period.
local hits = 0
debug.sethook(function() hits = hits + 1 end, "", 1 << 30)
local s = 0
for i = 1, 30000 do s = s + i % 7 end
debug.sethook()
print("sum", s, hits)
local t = {}
for i = 1, 3000 do t[i] = i * 2 end
local u = 0
for r = 1, 10 do for i = 1, #t do u = u + t[i] end end
print("u", u)
