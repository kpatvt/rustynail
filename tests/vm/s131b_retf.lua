-- Section 131B.1 (`retf` bits 13 / 14): side traces of function-entry / loop roots that pop their root frame into the caller.
-- 0. nbody's shape (bench/awfy/nbody.lua's advance / energy, 1500 steps): the popping side trace of advance must stop in front of the main
--    loop's back edge (bit 13) instead of running the main loop and the next call itself (a frame-linking exit at every call).
-- 1. the same shape with a smaller function.
-- 2. havlak's shape: a loop-free method called from a loop-free builder with a long continuation (bit 14 refuses that pop), and from a loop.
-- 3. a type change of the caller's loop value, an error raised in the callee behind the pops.

local sqrt = math.sqrt
local PI = 3.141592653589793
local SOLAR_MASS = 4 * PI * PI
local DAYS_PER_YEAR = 365.24

local Body = {}
Body.__index = Body
local function newBody(x, y, z, vx, vy, vz, mass)
  return setmetatable({ x = x, y = y, z = z, vx = vx * DAYS_PER_YEAR, vy = vy * DAYS_PER_YEAR,
    vz = vz * DAYS_PER_YEAR, mass = mass * SOLAR_MASS }, Body)
end
function Body:offsetMomentum(px, py, pz)
  self.vx = 0 - px / SOLAR_MASS
  self.vy = 0 - py / SOLAR_MASS
  self.vz = 0 - pz / SOLAR_MASS
end

local function newSystem()
  local bodies = {
    setmetatable({ x = 0, y = 0, z = 0, vx = 0, vy = 0, vz = 0, mass = SOLAR_MASS }, Body),
    newBody(4.84143144246472090e+00, -1.16032004402742839e+00, -1.03622044471123109e-01,
      1.66007664274403694e-03, 7.69901118419740425e-03, -6.90460016972063023e-05, 9.54791938424326609e-04),
    newBody(8.34336671824457987e+00, 4.12479856412430479e+00, -4.03523417114321381e-01,
      -2.76742510726862411e-03, 4.99852801234917238e-03, 2.30417297573763929e-05, 2.85885980666130812e-04),
    newBody(1.28943695621391310e+01, -1.51111514016986312e+01, -2.23307578892655734e-01,
      2.96460137564761618e-03, 2.37847173959480950e-03, -2.96589568540237556e-05, 4.36624404335156298e-05),
    newBody(1.53796971148509165e+01, -2.59193146099879641e+01, 1.79258772950371181e-01,
      2.68067772490389322e-03, 1.62824170038242295e-03, -9.51592254519715870e-05, 5.15138902046611451e-05),
  }
  local px, py, pz = 0.0, 0.0, 0.0
  for i = 1, #bodies do
    local b = bodies[i]
    px = px + b.vx * b.mass
    py = py + b.vy * b.mass
    pz = pz + b.vz * b.mass
  end
  bodies[1]:offsetMomentum(px, py, pz)
  return bodies
end

local function advance(bodies, dt)
  local n = #bodies
  for i = 1, n do
    local ib = bodies[i]
    for j = i + 1, n do
      local jb = bodies[j]
      local dx, dy, dz = ib.x - jb.x, ib.y - jb.y, ib.z - jb.z
      local dSq = dx * dx + dy * dy + dz * dz
      local distance = sqrt(dSq)
      local mag = dt / (dSq * distance)
      ib.vx = ib.vx - dx * jb.mass * mag
      ib.vy = ib.vy - dy * jb.mass * mag
      ib.vz = ib.vz - dz * jb.mass * mag
      jb.vx = jb.vx + dx * ib.mass * mag
      jb.vy = jb.vy + dy * ib.mass * mag
      jb.vz = jb.vz + dz * ib.mass * mag
    end
  end
  for i = 1, n do
    local b = bodies[i]
    b.x = b.x + dt * b.vx
    b.y = b.y + dt * b.vy
    b.z = b.z + dt * b.vz
  end
end

local function energy(bodies)
  local e = 0.0
  local n = #bodies
  for i = 1, n do
    local ib = bodies[i]
    e = e + 0.5 * ib.mass * (ib.vx * ib.vx + ib.vy * ib.vy + ib.vz * ib.vz)
    for j = i + 1, n do
      local jb = bodies[j]
      local dx, dy, dz = ib.x - jb.x, ib.y - jb.y, ib.z - jb.z
      e = e - (ib.mass * jb.mass) / sqrt(dx * dx + dy * dy + dz * dz)
    end
  end
  return e
end

do
  local bodies = newSystem()
  local e0 = energy(bodies)
  for _ = 1, 1500 do advance(bodies, 0.01) end
  print("0", string.format("%.9f %.9f", e0, energy(bodies)))
end

local function adv2(bs, dt)
  local n = #bs
  for i = 1, n do
    local b = bs[i]
    for j = i + 1, n do
      local c = bs[j]
      local d = b.x - c.x
      b.v = b.v - d * dt
      c.v = c.v + d * dt
    end
  end
  for i = 1, n do
    local b = bs[i]
    b.x = b.x + dt * b.v
  end
end
local bs = {}
for i = 1, 5 do bs[i] = { x = i * 1.5, v = 0.0 } end
for _ = 1, 3000 do adv2(bs, 0.01) end
local e = 0
for i = 1, #bs do e = e + bs[i].x * 3 + bs[i].v end
print("1", string.format("%.6f", e))

local Graph = {}
Graph.__index = Graph
function Graph:node(k)
  local n = self.nodes[k]
  if n == nil then
    n = { k = k, e = {} }
    self.nodes[k] = n
    self.count = self.count + 1
  end
  return n
end
local function link(a, b)
  a.e[#a.e + 1] = b
end
local function diamond(g, base)
  local a = g:node(base)
  local b = g:node(base + 1)
  local c = g:node(base + 2)
  local d = g:node(base + 3)
  link(a, b); link(a, c); link(b, d); link(c, d)
  local x = g:node(base + 1)
  link(x, a)
  return d.k + #a.e + #x.e
end
local total = 0
for _ = 1, 30 do
  local g = setmetatable({ nodes = {}, count = 0 }, Graph)
  local s = 0
  for i = 1, 150 do s = s + diamond(g, (i % 50) * 4) end
  for i = 1, 300 do s = s + g:node(i % 97).k end
  total = total + s + g.count
end
print("2", total)

local function step(t, k)
  local s = 0
  for i = 1, #t do s = s + t[i] * k end
  return s
end
local arr = { 1, 2, 3, 4, 5, 6 }
local acc = 0
for i = 1, 4000 do
  local k = i < 2500 and 2 or 2.5
  acc = acc + step(arr, k)
  if i == 3999 then
    local ok, msg = pcall(function() return step(arr, nil) end)
    acc = acc + (ok and 1 or 0)
    print("3e", ok, (tostring(msg):gsub("^.-:%d+: ", "")))
  end
end
print("3", acc)
