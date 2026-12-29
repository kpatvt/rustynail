-- Section 120D (S3, `lfp`): long strings carry a content fingerprint in the header; equality, ordering, table keys
-- (the PUC hash recovered from the fingerprint: `pairs` order of long keys) and hot comparison loops must not change.
local base = "the quick brown fox jumps over the lazy dog number "
local A, B = {}, {}
for k = 1, 64 do
  A[k] = base .. k
  B[k] = base .. (k % 64 + 1)
end
-- equal contents built twice (different objects), different tails, same tails with different heads
local same = 0
for k = 1, 64 do
  local c = base .. k
  if c == A[k] then same = same + 1 end
  if A[k] == B[k] then same = same + 1000 end
end
print("same", same)
assert(same == 64)
local t1 = string.rep("x", 60) .. "TAIL"
local t2 = string.rep("y", 60) .. "TAIL"
local t3 = string.rep("x", 60) .. "TAIL"
print(t1 == t2, t1 == t3, t1 < t2, t2 <= t1, #t1)
assert(t1 ~= t2 and t1 == t3)
-- hot loop: the trace compares long strings (equal / different, fingerprints and computed hashes mixed)
local acc = 0
for o = 1, 300 do
  for k = 1, 64 do
    if A[k] == B[k] then acc = acc + 1 end
    if A[k] == base .. k then acc = acc + 2 end
  end
end
print("acc", acc)
assert(acc == 38400)
-- the shape of lib/str_eq_long (one compare of two stored long strings per iteration: the fused compare of the trace)
local acc2 = 0
for o = 1, 400 do
  for k = 1, 64 do
    if A[k] == B[k] then acc2 = acc2 + 1 end
  end
end
print("acc2", acc2)
assert(acc2 == 0)
-- recorded with the outcome "equal" (equal contents, different objects), then different strings: the fused compare must leave
local C = {}
for k = 1, 64 do C[k] = k <= 40 and (base .. k) or (base .. (k + 1)) end
local acc3 = 0
for o = 1, 400 do
  for k = 1, 64 do
    if A[k] == C[k] then acc3 = acc3 + 1 end
  end
end
print("acc3", acc3)
assert(acc3 == 16000)
-- long strings as table keys: the hash is computed from the seed recovered from the fingerprint
local T = {}
for k = 1, 40 do T[base .. (k * 7)] = k end
local n, s = 0, 0
for k, v in pairs(T) do n = n + 1; s = s + v end
print("keys", n, s, T[base .. 7], T[base .. 280], T[base .. 1])
-- after hashing (the key use above computed the PUC hash: `extra` 1) the comparisons still agree
local h1 = base .. 7
local h2 = base .. 7
T[h1] = "a"
print(h1 == h2, T[h2], h1 == base .. 14)
assert(h1 == h2 and T[h2] == "a")
-- the order of `pairs` over long keys follows the PUC hash (equal to the reference with a pinned seed)
local order = {}
local O = {}
for k = 1, 12 do O[string.rep("k", 41) .. k] = k end
for k, v in pairs(O) do order[#order + 1] = v end
print("order", table.concat(order, ","))
-- (the PUC order with the seed pinned to 0, as `ref/55/build-seed0/lua` prints it)
if os.getenv("RUSTYNAIL_SEED") == "0" then
  assert(table.concat(order, ",") == "6,7,8,12,3,1,9,10,4,5,11,2")
end
-- string.format / concat / rep / sub results compared with literals
local f = string.format("%s-%d-%s", base, 42, string.rep("z", 10))
print(f == base .. "-42-zzzzzzzzzz", f:sub(1, #base) == base, #f)
