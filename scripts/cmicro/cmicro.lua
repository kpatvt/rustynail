-- Section 134C.0: compile microbenchmark. One hot loop (the kernel) is flushed and compiled again REPS times, so that the
-- run is dominated by the cost of recording + compiling one trace. Runs unchanged on rnlua and LuaJIT.
--   cmicro.lua KERNEL REPS      KERNEL = dot | hit | voxel | arith | field | fset
-- scripts/cmicro.sh sets the hot thresholds of both sides (LuaJIT `hotloop=1`; ours RUSTYNAIL_JIT_TRACE_HOT).
local which = arg and arg[1] or "dot"
local REPS = tonumber(arg and arg[2]) or 100
local N = 40
local sqrt = math.sqrt

local V = {}
V.__index = V
local function vec(x, y, z) return setmetatable({ x = x, y = y, z = z }, V) end
function V:sub(o) return vec(self.x - o.x, self.y - o.y, self.z - o.z) end
function V:dot(o) return self.x * o.x + self.y * o.y + self.z * o.z end

local Sphere = {}
Sphere.__index = Sphere
function Sphere:hit(o, d)
  local oc = o:sub(self.c)
  local b = oc:dot(d)
  local c = oc:dot(oc) - self.r * self.r
  local disc = b * b - c
  if disc < 0 then return nil end
  local s = sqrt(disc)
  local t = -b - s
  if t > 1e-4 then return t end
  t = -b + s
  if t > 1e-4 then return t end
  return nil
end

local PROXIMITY_RADIUS, VOXEL_SIZE = 1.0, 2.0
local function isInVoxel(voxel, motion)
  local init, fin = motion.posOne, motion.posTwo
  local xLo, xHi, yLo, yHi = voxel.x - PROXIMITY_RADIUS, voxel.x + VOXEL_SIZE + PROXIMITY_RADIUS,
    voxel.y - PROXIMITY_RADIUS, voxel.y + VOXEL_SIZE + PROXIMITY_RADIUS
  local t0, t1 = 0.0, 1.0
  local dx, dy = fin.x - init.x, fin.y - init.y
  if dx == 0.0 then
    if init.x < xLo or init.x > xHi then return false end
  else
    local a, b = (xLo - init.x) / dx, (xHi - init.x) / dx
    if a > b then a, b = b, a end
    if a > t0 then t0 = a end
    if b < t1 then t1 = b end
  end
  if dy == 0.0 then
    if init.y < yLo or init.y > yHi then return false end
  else
    local a, b = (yLo - init.y) / dy, (yHi - init.y) / dy
    if a > b then a, b = b, a end
    if a > t0 then t0 = a end
    if b < t1 then t1 = b end
  end
  return t0 <= t1
end

local a, b = vec(1.5, 2.5, 3.5), vec(0.5, -1.25, 2.0)
local sph = setmetatable({ c = vec(0, 1, 6), r = 1, col = vec(0.9, 0.2, 0.2), refl = 0.3 }, Sphere)
local eye, dir = vec(0, 1.5, -3), vec(0.05, -0.04, 0.998)
local voxel = { x = 2.0, y = 4.0 }
local motion = { posOne = vec(2.5, 3.0, 0.0), posTwo = vec(3.5, 5.5, 0.0) }

local kernels = {}
function kernels.dot()
  local s = 0
  for i = 1, N do s = s + a:dot(b) end
  return s
end
function kernels.hit()
  local s = 0
  for i = 1, N do
    local t = sph:hit(eye, dir)
    if t then s = s + t end
  end
  return s
end
function kernels.voxel()
  local n = 0
  for i = 1, N do
    if isInVoxel(voxel, motion) then n = n + 1 end
  end
  return n
end
function kernels.arith()
  local s, x = 0, 0.5
  for i = 1, N do
    x = x * 1.0001 + i
    s = s + (x - i * 0.5) / (i + 1)
  end
  return s
end

-- section 136G: field-access kernels (GETFIELD / SETFIELD dominated)
local P = { x = 1.5, y = 2.5, z = 3.5, m = 2.0, vx = 0.1, vy = 0.2, vz = 0.3, w = 0.5 }
local Q = { x = 0.5, y = -1.25, z = 2.0, m = 1.0, vx = 0.01, vy = 0.02, vz = 0.03, w = 0.25 }
function kernels.field()
  local s = 0
  for i = 1, N do
    local p, q = P, Q
    s = s + p.x * q.x + p.y * q.y + p.z * q.z + p.m * q.m + p.vx * q.vx + p.vy * q.vy + p.vz * q.vz + p.w * q.w
  end
  return s
end
function kernels.fset()
  for i = 1, N do
    local p, q = P, Q
    p.vx = p.vx + q.x * 1e-9
    p.vy = p.vy + q.y * 1e-9
    p.vz = p.vz + q.z * 1e-9
    q.w = p.w + q.m
  end
  return P.vx
end

local k = kernels[which]
local flush = jit and jit.flush or function() end
local r = 0
for rep = 1, REPS do
  flush()
  r = k()
end
print(which, REPS, r)
