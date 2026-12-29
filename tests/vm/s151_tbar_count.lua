-- section 151B.1 (tbardedupe): the barrier shape of one loop. T, V and W are loop-invariant. Per iteration the stores T[1] = V, T[2] = W,
-- T[3] = V, T[4] = V make barriers (T,V) (T,W) (T,V) (T,V) on one table: the third and fourth are repeats of the first (no collector step
-- between), the second is another value and stays. The pre-roll copy and the body copy each drop two (the body starts after its own poll:
-- the pre-roll's barriers do not cover it). tr_core `s151b_tbardedupe_count` checks the number of dropped barriers.
local T, V, W = { false, false, false, false }, {}, {}
collectgarbage()
local function run(n)
  for _ = 1, n do
    T[1] = V
    T[2] = W
    T[3] = V
    T[4] = V
  end
end
run(100000)
assert(T[1] == V and T[2] == W and T[3] == V and T[4] == V)
print("ok")
