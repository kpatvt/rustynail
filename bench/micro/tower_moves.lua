-- Towers push/pop path in a loop: LuaJIT 6.5 instr/move, ours ~24 (docs: loop-body redundancy handles, 2026-12-04). Run: rnlua tower_moves.lua [N]
local N = tonumber(arg and arg[1]) or 200000
local Disk = {}; Disk.__index = Disk
local function newDisk(size) return setmetatable({ size = size, nxt = nil }, Disk) end
local Towers = {}; Towers.__index = Towers
function Towers:pushDisk(disk, pile)
  local top = self.piles[pile]
  if top ~= nil and disk.size >= top.size then error("big") end
  disk.nxt = top
  self.piles[pile] = disk
end
function Towers:popDiskFrom(pile)
  local top = self.piles[pile]
  if top == nil then error("empty") end
  self.piles[pile] = top.nxt
  top.nxt = nil
  return top
end
function Towers:moveTopDisk(from, to)
  self:pushDisk(self:popDiskFrom(from), to)
  self.movesDone = self.movesDone + 1
end
local t = setmetatable({ piles = {}, movesDone = 0 }, Towers)
t:pushDisk(newDisk(2), 1); t:pushDisk(newDisk(1), 1)
for i = 1, N do
  t:moveTopDisk(1, 2); t:moveTopDisk(2, 1)
end
print(t.movesDone)
