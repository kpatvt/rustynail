-- a loop that waits for a finalizer (as gc.lua's GC1/GC2) must finish once its trace is installed (gcdefer bit 0 hung it)
local function GC1 ()
  local u
  local b
  local finish = false
  u = setmetatable({}, {__gc = function () finish = true end})
  b = {34}
  repeat u = {} until finish
  assert(b[1] == 34)
end
local function GC2 ()
  local u
  local finish = false
  u = {setmetatable({}, {__gc = function () finish = true end})}
  local b = {34}
  repeat u = {{}} until finish
  assert(b[1] == 34)
end
for i = 1, 40 do GC1(); GC2() end
print("ok")
