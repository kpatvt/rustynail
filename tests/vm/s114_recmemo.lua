-- Section 114C: the recorder's memo of the header guards of a hash access (valid within one forwarding epoch) and the memo of its
-- constants (64 direct-mapped entries). The loops read a field, change the table's hash part (key insertions, a rehash, a table
-- allocated on the trace), then read fields of the same table reference again; and they name more constants than the memo has entries.

-- 1. reads of one table reference around insertions into it (every insertion is a header barrier of the recording)
local function around_inserts(n)
  local t = { a = 1, b = 2 }
  local s = 0
  for i = 1, n do
    s = s + t.a
    t["k" .. (i % 40)] = i
    s = s + t.a + t.b
    if i % 50 == 0 then
      for j = 1, 20 do
        t["r" .. i .. "_" .. j] = j
      end
    end
    s = s + t.b
  end
  return s
end
print("1", around_inserts(300))

-- 2. a table made on the trace: insertions into it, reads of an older table in between
local function fresh_tables(n)
  local base = { x = 3, y = 4 }
  local acc = 0
  for i = 1, n do
    local t = { p = i }
    acc = acc + base.x + t.p
    t.q = i * 2
    t.r = base.y
    acc = acc + t.q + t.r + base.x
    t["z" .. (i % 7)] = 1
    acc = acc + t.p + base.y
  end
  return acc
end
print("2", fresh_tables(300))

-- 3. a call that inserts between two reads of the caller's table
local function grow(o, i)
  o["g" .. (i % 30)] = i
  return o.v
end
local function around_calls(n)
  local obj = { v = 10, w = 20 }
  local g = 0
  for i = 1, n do
    g = g + obj.v + obj.w
    g = g + grow(obj, i)
    g = g + obj.w + obj.v
  end
  return g
end
print("3", around_calls(300))

-- 4. more constants than the memo's 64 entries (integers, floats and field names)
local function constants(n)
  local c = { f1 = 1, f2 = 2, f3 = 3, f4 = 4, f5 = 5, f6 = 6, f7 = 7, f8 = 8, f9 = 9, f10 = 10, f11 = 11, f12 = 12 }
  local h = 0
  for i = 1, n do
    h = h + i * 3 + 17 + 29 * 31 - 37 + 41 % 7 + 43 + 47 + 53 + 59 + 61 + 67 + 71 + 73 + 79 + 83
    h = h + (i % 97) + (i % 89) + (i % 101) + (i % 103) + (i % 107) + (i % 109) + (i % 113) + (i % 127)
    h = h + c.f1 + c.f2 + c.f3 + c.f4 + c.f5 + c.f6 + c.f7 + c.f8 + c.f9 + c.f10 + c.f11 + c.f12
    h = h + (i % 131) + (i % 137) + (i % 139) + (i % 149) + (i % 151) + (i % 157) + (i % 163) + (i % 167)
    h = h + (i % 173) + (i % 179) + (i % 181) + (i % 191) + (i % 193) + (i % 197) + (i % 199) + (i % 211)
    h = h + (i % 223) + (i % 227) + (i % 229) + (i % 233) + (i % 239) + (i % 241) + (i % 251) + (i % 257)
    h = h + (i % 263) + (i % 269) + (i % 271) + (i % 277) + (i % 281) + (i % 283) + (i % 293) + (i % 307)
    h = h + math.floor(i * 0.5) + math.floor(i * 0.25) + math.floor(i * 0.125)
  end
  return h
end
print("4", constants(300))
