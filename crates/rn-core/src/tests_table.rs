//! Table tests: model-based property tests, border invariants, iteration order, resizing.
use crate::heap::Heap;
use crate::table::{TableError, TableRef};
use crate::value::Value;
use std::collections::HashMap;

pub(crate) struct Rng(pub u64);
impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545F4914F6CDD1D)
    }
    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
enum K {
    Int(i64),
    Flt(u64),
    Bool(bool),
    Str(Vec<u8>),
}

fn norm(v: &Value) -> Option<K> {
    if let Some(i) = v.as_int() {
        return Some(K::Int(i));
    }
    if let Some(f) = v.as_float() {
        if f.is_nan() {
            return None;
        }
        if let Some(i) = crate::number::float_to_int(f, crate::number::F2I::Eq) {
            return Some(K::Int(i));
        }
        return Some(K::Flt(f.to_bits()));
    }
    if let Some(b) = v.as_bool() {
        return Some(K::Bool(b));
    }
    v.as_string().map(|s| K::Str(s.as_bytes().to_vec()))
}

fn key_pool(h: &mut Heap) -> Vec<Value> {
    let mut keys = Vec::new();
    for i in -5i64..40 {
        keys.push(Value::int(i));
    }
    for i in [
        i64::MAX,
        i64::MIN,
        i64::MAX - 1,
        1 << 31,
        (1 << 31) + 1,
        1 << 32,
        (1 << 53) + 1,
        1 << 53,
        -(1 << 53),
        100,
        1000,
        1001,
        4096,
        4097,
        65536,
    ] {
        keys.push(Value::int(i));
    }
    for f in [
        0.0,
        -0.0,
        1.5,
        -2.5,
        2.0,
        3.0,
        1e300,
        f64::INFINITY,
        f64::NEG_INFINITY,
        9007199254740992.0,
        1e15,
        0.1,
    ] {
        keys.push(Value::float(f));
    }
    keys.push(Value::TRUE);
    keys.push(Value::FALSE);
    for i in 0..30 {
        let s = h.new_str(format!("k{i}").as_bytes()).unwrap();
        keys.push(Value::string(s));
    }
    for i in 0..6 {
        let s = h
            .new_str(format!("a long string key number {i} with more than forty bytes").as_bytes())
            .unwrap();
        keys.push(Value::string(s));
    }
    keys
}

fn check_all(t: TableRef, model: &HashMap<K, Value>, h: &Heap) {
    // traversal visits exactly the model's entries
    let mut seen = HashMap::new();
    let mut k = Value::NIL;
    while let Some((nk, nv)) = t.next(&k).unwrap() {
        let key = norm(&nk).expect("valid key");
        assert!(seen.insert(key, nv).is_none(), "key visited twice");
        k = nk;
    }
    assert_eq!(seen.len(), model.len());
    for (key, v) in model {
        let got = seen.get(key).unwrap_or_else(|| panic!("missing {key:?}"));
        assert!(got.raw_equal(v), "{key:?}: {got:?} vs {v:?}");
    }
    // border invariant
    let n = t.len(h);
    if n == 0 {
        assert!(t.get_int(1).is_nil());
    } else {
        assert!(!t.get_int(n as i64).is_nil(), "t[n] nil for n={n}");
        if n < i64::MAX as u64 {
            assert!(t.get_int(n as i64 + 1).is_nil(), "t[n+1] present for n={n}");
        }
    }
}

fn run_model(seed: u64, ops: usize) {
    let mut h = Heap::new(seed as u32).unwrap();
    let keys = key_pool(&mut h);
    let t = h.new_table().unwrap();
    let mut model: HashMap<K, Value> = HashMap::new();
    let mut r = Rng(seed.wrapping_mul(0x9E3779B97F4A7C15) | 1);
    let mut counter = 0i64;
    // bias towards a sequence region sometimes
    let dense = r.below(3) == 0;
    for step in 0..ops {
        let key = if dense && r.below(4) != 0 {
            Value::int(r.below(80) as i64 + 1)
        } else {
            keys[r.below(keys.len() as u64) as usize]
        };
        match r.below(12) {
            0..=4 => {
                counter += 1;
                let v = Value::int(counter);
                match t.set(&mut h, &key, &v) {
                    Ok(()) => {
                        model.insert(norm(&key).unwrap(), v);
                    }
                    Err(e) => assert_eq!(e, TableError::NanIndex),
                }
            }
            5..=6 => {
                t.set(&mut h, &key, &Value::NIL).ok();
                if let Some(k) = norm(&key) {
                    model.remove(&k);
                }
            }
            7 => {
                let got = t.get(&key);
                match norm(&key).and_then(|k| model.get(&k)) {
                    Some(v) => assert!(got.raw_equal(v)),
                    None => assert!(got.is_nil()),
                }
            }
            8 => {
                // append at the border
                let n = t.len(&h);
                counter += 1;
                let v = Value::int(counter);
                t.set_int(&mut h, n as i64 + 1, &v).unwrap();
                model.insert(K::Int(n as i64 + 1), v);
            }
            9 => {
                // remove the last element of the sequence
                let n = t.len(&h);
                if n > 0 {
                    t.set_int(&mut h, n as i64, &Value::NIL).unwrap();
                    model.remove(&K::Int(n as i64));
                }
            }
            10 => {
                // explicit resize keeping contents (shrinking the array moves entries to the hash)
                let na = r.below(70) as u32;
                let nh = model.len() as u32 + r.below(10) as u32; // must hold every entry
                t.resize(&mut h, na, nh).unwrap();
            }
            _ => {
                // traversal with assignment to existing fields
                let mut k = Value::NIL;
                while let Some((nk, _)) = t.next(&k).unwrap() {
                    if r.below(3) == 0 {
                        counter += 1;
                        let v = Value::int(counter);
                        t.set(&mut h, &nk, &v).unwrap();
                        model.insert(norm(&nk).unwrap(), v);
                    } else if r.below(5) == 0 {
                        t.set(&mut h, &nk, &Value::NIL).unwrap();
                        model.remove(&norm(&nk).unwrap());
                    }
                    k = nk;
                }
            }
        }
        if step % 16 == 0 {
            check_all(t, &model, &h);
        }
    }
    check_all(t, &model, &h);
}

#[test]
fn model_random_ops() {
    let (seeds, ops) = if cfg!(miri) { (3, 150) } else { (400, 600) };
    for seed in 1..=seeds {
        run_model(seed, ops);
    }
}

#[test]
fn nil_and_nan_keys_rejected() {
    let mut h = Heap::new(0).unwrap();
    let t = h.new_table().unwrap();
    assert_eq!(
        t.set(&mut h, &Value::NIL, &Value::int(1)),
        Err(TableError::NilIndex)
    );
    assert_eq!(
        t.set(&mut h, &Value::float(f64::NAN), &Value::int(1)),
        Err(TableError::NanIndex)
    );
    // setting nil on an absent nil/NaN key is not an error in the reference only when the value is
    // nil; here it is an error too (the VM never gets there for nil values)
    assert!(t.get(&Value::NIL).is_nil());
    assert!(t.get(&Value::float(f64::NAN)).is_nil());
}

#[test]
fn float_keys_normalise() {
    let mut h = Heap::new(0).unwrap();
    let t = h.new_table().unwrap();
    t.set(&mut h, &Value::float(2.0), &Value::int(20)).unwrap();
    assert_eq!(t.get_int(2).as_int(), Some(20));
    t.set(&mut h, &Value::float(-0.0), &Value::int(7)).unwrap();
    assert_eq!(t.get_int(0).as_int(), Some(7));
    t.set(&mut h, &Value::float(0.5), &Value::int(5)).unwrap();
    assert_eq!(t.get(&Value::float(0.5)).as_int(), Some(5));
}

#[test]
fn sequence_growth_sizes_match_reference() {
    // appending 1..=n through `t[#t+1]` yields power-of-two array sizes like the reference
    let mut h = Heap::new(0).unwrap();
    let t = h.new_table().unwrap();
    for i in 1..=100i64 {
        t.set_int(&mut h, i, &Value::int(i)).unwrap();
    }
    assert_eq!(t.array_size(), 128);
    assert_eq!(t.len(&h), 100);
    for i in 1..=100i64 {
        assert_eq!(t.get_int(i).as_int(), Some(i));
    }
}

#[test]
fn len_with_hash_part_keys() {
    let mut h = Heap::new(0).unwrap();
    let t = h.new_table().unwrap();
    t.resize(&mut h, 0, 16).unwrap();
    for i in 1..=10i64 {
        t.set_int(&mut h, i, &Value::TRUE).unwrap();
    }
    assert_eq!(t.len(&h), 10);
    t.set_int(&mut h, 11, &Value::TRUE).unwrap();
    assert_eq!(t.len(&h), 11);
    t.set_int(&mut h, 1 << 40, &Value::TRUE).unwrap();
    assert_eq!(t.len(&h), 11);
}

#[test]
fn invalid_next_key() {
    let mut h = Heap::new(0).unwrap();
    let t = h.new_table().unwrap();
    t.set_int(&mut h, 1, &Value::TRUE).unwrap();
    assert_eq!(
        t.next(&Value::int(12345)).unwrap_err(),
        TableError::InvalidNextKey
    );
}

#[test]
fn tm_cache_flags() {
    use crate::meta::Tm;
    let mut h = Heap::new(0).unwrap();
    let mt = h.new_table().unwrap();
    assert!(h.fast_tm(Some(mt), Tm::Index).is_none());
    assert!(TableRef::no_tm(Some(mt), Tm::Index)); // cached absence
    let name = h.new_str(b"__index").unwrap();
    mt.set(&mut h, &Value::string(name), &Value::TRUE).unwrap(); // invalidates cache
    assert!(!TableRef::no_tm(Some(mt), Tm::Index));
    assert!(h.fast_tm(Some(mt), Tm::Index).is_some());
}

#[test]
fn node_is_24_bytes() {
    assert_eq!(std::mem::size_of::<crate::table::Node>(), 24);
}

/// A1: `plan_shortstr_insert` + `InsertPlan::apply` predict exactly the hash part the real insertion leaves, for every key
/// order and size (the plan is `None` only for the shapes it declines: a moved colliding node, a rehash, a hash part over 8 nodes).
#[test]
fn insert_plan_matches_the_real_insertion() {
    let mut h = Heap::new(0).unwrap();
    let mut rng = Rng(0x9E3779B97F4A7C15);
    let (mut some, mut none, mut chained) = (0, 0, 0);
    for round in 0..400 {
        let nodes = [1u32, 2, 4, 8][round % 4];
        let t = h.new_table().unwrap();
        t.resize(&mut h, (round % 3) as u32, nodes).unwrap();
        assert!(
            t.plan_shortstr_insert(h.new_str(b"probe").unwrap())
                .is_some()
                || nodes >= 1
        );
        let mut img = t.hash_image();
        let mut tracked = true;
        for k in 0..nodes {
            let name = format!("f{}_{}", rng.below(1000), k);
            let key = h.new_str(name.as_bytes()).unwrap();
            let plan = t.plan_shortstr_insert(key);
            let mut want = img.clone();
            if let Some(p) = &plan {
                p.apply(&mut want, key.as_ptr() as usize as u64);
                some += 1;
                chained += usize::from(p.node != p.main);
            } else {
                none += 1;
            }
            t.set(&mut h, &Value::string(key), &Value::TRUE).unwrap();
            let got = t.hash_image();
            if plan.is_some() && tracked {
                assert_eq!(got, want, "round {round} key {k}");
                assert_eq!(t.flags() & crate::meta::MASKFLAGS, 0);
            }
            // a declined shape (or a rehash) may leave any layout: the next predictions start from what the table holds
            tracked = plan.is_some() || tracked;
            img = got;
        }
    }
    assert!(
        some > 400 && chained > 20 && none > 0,
        "some {some} none {none} chained {chained}"
    );
}

/// F1: `next_hinted` is `next` for any hint: after each real step the hint is the returned position, and arbitrary (stale, foreign, out of
/// range) hints and keys never change the result or the error of `next`.
#[test]
fn next_hinted_equals_next() {
    let mut h = Heap::new(7).unwrap();
    let keys = key_pool(&mut h);
    let mut rng = Rng(0xF1F1_0001);
    for round in 0..60 {
        let t = h.new_table().unwrap();
        let other = h.new_table().unwrap();
        let n = 1 + rng.below(60) as usize;
        for _ in 0..n {
            let k = keys[rng.below(keys.len() as u64) as usize];
            t.set(&mut h, &k, &Value::int(rng.below(100) as i64))
                .unwrap();
            let k2 = keys[rng.below(keys.len() as u64) as usize];
            other.set(&mut h, &k2, &Value::TRUE).unwrap();
        }
        // a full traversal with the carried hint, against the plain one
        let mut hint = 0u32;
        let (mut kh, mut kp) = (Value::NIL, Value::NIL);
        loop {
            let a = t.next_hinted(&kh, &mut hint).unwrap();
            let b = t.next(&kp).unwrap();
            match (a, b) {
                (None, None) => break,
                (Some((ak, av)), Some((bk, bv))) => {
                    assert!(ak.raw_equal(&bk) && av.raw_equal(&bv), "round {round}");
                    kh = ak;
                    kp = bk;
                }
                _ => panic!("traversals differ in length (round {round})"),
            }
            // some rounds interleave a step on another table (the hint now belongs to that table)
            if rng.below(3) == 0 {
                let ok = if rng.below(2) == 0 {
                    Value::NIL
                } else {
                    keys[rng.below(keys.len() as u64) as usize]
                };
                let _ = other.next_hinted(&ok, &mut hint);
            }
            // some rounds clear the value of the key just returned (the allowed modification during a traversal)
            if rng.below(4) == 0 {
                t.set(&mut h, &kh, &Value::NIL).unwrap();
            }
        }
        // arbitrary hints and keys, valid or not
        for _ in 0..80 {
            let k = if rng.below(5) == 0 {
                Value::NIL
            } else {
                keys[rng.below(keys.len() as u64) as usize]
            };
            let mut hint = rng.below(100) as u32;
            let a = t.next_hinted(&k, &mut hint);
            let b = t.next(&k);
            match (a, b) {
                (Ok(None), Ok(None)) => {}
                (Ok(Some((ak, av))), Ok(Some((bk, bv)))) => {
                    assert!(ak.raw_equal(&bk) && av.raw_equal(&bv))
                }
                (Err(x), Err(y)) => assert_eq!(x, y),
                (x, y) => panic!("differ: {x:?} vs {y:?}"),
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// C22: specialised growth paths (`resize_hash`, `rehash_append`, spare array capacity) against the generic path
// ---------------------------------------------------------------------------------------------

/// Everything observable about a table's layout and accounting.
#[allow(clippy::type_complexity)]
fn fingerprint(
    t: TableRef,
    h: &Heap,
) -> (
    u32,
    u64,
    usize,
    u8,
    crate::table::HashImage,
    Vec<(Vec<u8>, i64)>,
    u64,
) {
    let mut order = Vec::new();
    let mut k = Value::NIL;
    while let Some((nk, nv)) = t.next(&k).unwrap() {
        let kb = if let Some(i) = nk.as_int() {
            format!("i{i}").into_bytes()
        } else if let Some(s) = nk.as_string() {
            s.as_bytes().to_vec()
        } else {
            format!("{nk:?}").into_bytes()
        };
        order.push((kb, nv.as_int().unwrap_or(-1)));
        k = nk;
    }
    // (before `len`, which moves the 5.4 limit)
    let limit = t.limit_image();
    (
        t.array_size(),
        limit,
        t.hash_size(),
        t.lsizenode(),
        t.hash_image(),
        order,
        t.len(h),
    )
}

/// Run one random op sequence on two tables of one heap in lockstep, the first with the specialised growth paths, the second with
/// them disabled (generic counting + `resize`): after every op the layouts (array size, length hint, node vector with chain
/// links and `lastfree`, traversal order, border) and the bytes the op added to the heap must be equal.
fn growth_lockstep(seed: u64, ops: usize) {
    let mut h = Heap::new(7).unwrap();
    let all = key_pool(&mut h);
    let mut r = Rng(seed.wrapping_mul(0x9E3779B97F4A7C15) | 1);
    // a sub-pool of the keys: small pools make collisions and re-growth of the same shapes frequent
    let strs: Vec<Value> = all
        .iter()
        .copied()
        .filter(|v| v.as_string().is_some())
        .collect();
    let mode = r.below(5);
    let pool: Vec<Value> = (0..1 + r.below(10))
        .map(|_| strs[r.below(strs.len() as u64) as usize])
        .collect();
    let mut fast = h.new_table().unwrap();
    let mut slow = h.new_table().unwrap();
    let mut counter = 0i64;
    for step in 0..ops {
        let n = fast.array_size() as i64;
        let key = match (mode, r.below(6)) {
            (_, 0..=1) => Value::int(n + 1), // the append the shortcut handles
            (0, _) => Value::int(r.below(12) as i64 + 1),
            (1, _) => pool[r.below(pool.len() as u64) as usize],
            (2, _) => Value::int(n + 1 + r.below(3) as i64),
            (3, _) => all[r.below(all.len() as u64) as usize],
            _ => {
                if r.below(2) == 0 {
                    pool[r.below(pool.len() as u64) as usize]
                } else {
                    Value::int(n + r.below(4) as i64)
                }
            }
        };
        counter += 1;
        let (val, resize) = match r.below(10) {
            0..=1 => (Value::NIL, None),
            2 => (
                Value::int(counter),
                Some((r.below(9) as u32, r.below(9) as u32)),
            ),
            _ => (Value::int(counter), None),
        };
        let mut res = [Ok(()), Ok(())];
        let mut dbytes = [0usize; 2];
        for (j, t) in [fast, slow].into_iter().enumerate() {
            crate::table::NO_FAST_GROWTH.with(|c| c.set(j == 1));
            let before = h.total_bytes();
            res[j] = match resize {
                Some((na, nh)) => {
                    // keep every live entry: grow the hash part to the entry count
                    let live = fingerprint(t, &h).5.len() as u32;
                    t.resize(&mut h, na, nh.max(live))
                }
                None => t.set(&mut h, &key, &val),
            };
            dbytes[j] = h.total_bytes().wrapping_sub(before);
        }
        crate::table::NO_FAST_GROWTH.with(|c| c.set(false));
        assert_eq!(res[0], res[1], "seed {seed} step {step}");
        assert_eq!(
            dbytes[0], dbytes[1],
            "seed {seed} step {step}: accounted bytes"
        );
        assert_eq!(
            fingerprint(fast, &h),
            fingerprint(slow, &h),
            "seed {seed} step {step}: layout"
        );
        // SAFETY: live tables.
        assert_eq!(unsafe { (*fast.as_ptr()).byte_size() }, unsafe {
            (*slow.as_ptr()).byte_size()
        });
        if step % 97 == 96 {
            // start over with fresh tables: more shapes from small sizes
            fast = h.new_table().unwrap();
            slow = h.new_table().unwrap();
        }
    }
}

#[test]
fn growth_fast_paths_match_generic() {
    let (seeds, ops) = if cfg!(miri) { (3, 100) } else { (1500, 300) };
    for seed in 1..=seeds {
        growth_lockstep(seed, ops);
    }
}

/// 215BX: `grow_append` (the append to a full array part of a table without a hash part, through `set_int`) and the one-node shortcut of
/// `rehash_append`, against the generic path (counting + `resize`): tables that start empty, with a one-node hash part (a live key of every
/// class: zero, negative, beyond 2^31, in the array range, float, string; or a dead node), with two or three nodes, with a hole in the
/// array part; then a mix of appends (`set_int` and `set`), nil stores, appends past `asize + 1` and other keys. After every operation
/// the layouts (sizes, length hint, node vector with chain links and `lastfree`, traversal order, border), the results and the bytes the
/// operation accounted must be equal.
fn grow_append_lockstep(seed: u64, ops: usize) {
    let mut h = Heap::new(13).unwrap();
    let mut r = Rng(seed.wrapping_mul(0x9E3779B97F4A7C15) | 1);
    let strs: Vec<Value> = (0..4)
        .map(|i| Value::string(h.new_str(format!("g{seed}_{i}").as_bytes()).unwrap()))
        .collect();
    let starts: [Option<Value>; 12] = [
        None,
        Some(Value::int(0)),
        Some(Value::int(-1)),
        Some(Value::int(1 << 40)),
        Some(Value::int(1 << 31)),
        Some(Value::int(2)),
        Some(Value::int(3)),
        Some(Value::int(9)),
        Some(Value::float(1.5)),
        Some(strs[0]),
        Some(Value::boolean(true)),
        Some(Value::int(1)),
    ];
    for round in 0..40 {
        let pair = [h.new_table().unwrap(), h.new_table().unwrap()];
        let start = starts[r.below(starts.len() as u64) as usize];
        let extra = r.below(6); // 0: none, 1: a second key (two nodes), 2: a third, 3: a dead entry, 4: a presized hash part, 5: a hole
        let n0 = r.below(10) as i64;
        let presize = 1 + r.below(3) as u32;
        for (j, t) in pair.into_iter().enumerate() {
            crate::table::NO_FAST_GROWTH.with(|c| c.set(j == 1));
            if extra == 4 {
                t.resize(&mut h, 0, presize).ok();
            }
            if let Some(k) = start {
                t.set(&mut h, &k, &Value::int(7)).unwrap();
                if extra == 3 {
                    t.set(&mut h, &k, &Value::NIL).unwrap();
                }
            }
            if extra == 1 || extra == 2 {
                t.set(&mut h, &Value::float(2.5), &Value::int(8)).unwrap();
            }
            if extra == 2 {
                t.set(&mut h, &strs[1], &Value::int(9)).unwrap();
            }
            for i in 1..=n0 {
                t.set_int(&mut h, i, &Value::int(i)).unwrap();
            }
            if extra == 5 && n0 > 0 {
                t.set_int(&mut h, 1 + n0 / 2, &Value::NIL).unwrap();
            }
        }
        crate::table::NO_FAST_GROWTH.with(|c| c.set(false));
        assert_eq!(
            fingerprint(pair[0], &h),
            fingerprint(pair[1], &h),
            "seed {seed} round {round}: start"
        );
        let mut counter = 0i64;
        for step in 0..ops {
            let n = pair[0].array_size() as i64;
            let op = r.below(12);
            let (key, val) = match op {
                0..=6 => (Value::int(n + 1), Value::int(step as i64 + 1)),
                7 => (Value::int(r.below(n as u64 + 2) as i64), Value::NIL),
                8 => (Value::int(n + 2 + r.below(3) as i64), Value::int(1)),
                9 => (strs[r.below(4) as usize], Value::int(2)),
                10 => (Value::int(-(r.below(3) as i64)), Value::int(3)),
                _ => (Value::float(0.5 + r.below(3) as f64), Value::int(4)),
            };
            counter += 1;
            let mut res = [Ok(()), Ok(())];
            let mut dbytes = [0usize; 2];
            for (j, t) in pair.into_iter().enumerate() {
                crate::table::NO_FAST_GROWTH.with(|c| c.set(j == 1));
                let before = h.total_bytes();
                res[j] = match key.as_int() {
                    Some(i) if counter % 3 != 0 => t.set_int(&mut h, i, &val),
                    _ => t.set(&mut h, &key, &val),
                };
                dbytes[j] = h.total_bytes().wrapping_sub(before);
            }
            crate::table::NO_FAST_GROWTH.with(|c| c.set(false));
            assert_eq!(res[0], res[1], "seed {seed} round {round} step {step}");
            assert_eq!(
                dbytes[0], dbytes[1],
                "seed {seed} round {round} step {step}: accounted bytes (start {start:?} extra {extra} n0 {n0} op {op} key {key:?} asize {n})"
            );
            assert_eq!(
                fingerprint(pair[0], &h),
                fingerprint(pair[1], &h),
                "seed {seed} round {round} step {step}: layout (op {op})"
            );
        }
    }
}

#[test]
fn grow_append_matches_generic() {
    let (seeds, ops) = if cfg!(miri) { (2, 30) } else { (600, 70) };
    for seed in 1..=seeds {
        grow_append_lockstep(seed, ops);
    }
}

/// L2: `insert_small` (the first two keys of a fresh table without the general rehash chain) against the general path: fresh tables (no
/// array part, constructors with a one-node hash part, a key deleted again, integer and float keys in the one-node part) get 1 to 4
/// insertions of keys from a small pool (so that two keys collide in a two-node part often); after every insertion the layout (sizes,
/// node keys / links, traversal order, border) and the accounted bytes must equal those of the same table built with the switch off.
fn smallins_lockstep(seed: u64, tables: usize) {
    let mut h = Heap::new(11).unwrap();
    let all = key_pool(&mut h);
    let mut r = Rng(seed.wrapping_mul(0x9E3779B97F4A7C15) | 1);
    let strs: Vec<Value> = all
        .iter()
        .copied()
        .filter(|v| v.as_string().is_some_and(|s| s.len() <= 40))
        .collect();
    let pool: Vec<Value> = (0..2 + r.below(6))
        .map(|_| strs[r.below(strs.len() as u64) as usize])
        .collect();
    for tn in 0..tables {
        let pair = [h.new_table().unwrap(), h.new_table().unwrap()];
        // the start: empty, a one-node constructor part holding a string / integer / float key, or that key deleted again
        let start = r.below(6);
        let first = match start {
            1 | 4 => Some(all[r.below(all.len() as u64) as usize]),
            2 => Some(Value::int(r.below(40) as i64 - 5)),
            3 => Some(pool[r.below(pool.len() as u64) as usize]),
            _ => None,
        };
        for t in pair {
            if let Some(k) = first {
                t.resize(&mut h, 0, 1).unwrap();
                t.set(&mut h, &k, &Value::int(7)).unwrap();
                if start == 4 {
                    t.set(&mut h, &k, &Value::NIL).unwrap();
                }
            }
        }
        for step in 0..1 + r.below(4) {
            let key = match r.below(9) {
                0 => all[r.below(all.len() as u64) as usize],
                1 => Value::int(r.below(6) as i64),
                // a string that was never a key (its hash is computed on first use, I-H)
                2 => Value::string(
                    h.new_str(format!("fresh{seed}_{tn}_{step}").as_bytes())
                        .unwrap(),
                ),
                _ => pool[r.below(pool.len() as u64) as usize],
            };
            let val = if r.below(9) == 0 {
                Value::NIL
            } else {
                Value::int(step as i64 + 1)
            };
            let mut res = [Ok(()), Ok(())];
            let mut dbytes = [0usize; 2];
            for (j, t) in pair.into_iter().enumerate() {
                crate::table::NO_INSERT_SMALL.with(|c| c.set(j == 1));
                let before = h.total_bytes();
                res[j] = t.set(&mut h, &key, &val);
                dbytes[j] = h.total_bytes().wrapping_sub(before);
                // every key the traversal shows is found by a lookup, with its value (checked before the other table's insertion: an
                // interned key is shared, the general path would compute a fresh string's hash for both)
                let mut k = Value::NIL;
                while let Some((nk, nv)) = t.next(&k).unwrap() {
                    assert!(
                        t.get(&nk).raw_equal(&nv),
                        "seed {seed} table {tn} step {step}: lookup ({j})"
                    );
                    k = nk;
                }
            }
            crate::table::NO_INSERT_SMALL.with(|c| c.set(false));
            assert_eq!(res[0], res[1], "seed {seed} table {tn} step {step}");
            assert_eq!(
                dbytes[0], dbytes[1],
                "seed {seed} table {tn} step {step}: accounted bytes"
            );
            assert_eq!(
                fingerprint(pair[0], &h),
                fingerprint(pair[1], &h),
                "seed {seed} table {tn} step {step}: layout"
            );
        }
    }
}

#[test]
fn smallins_matches_generic() {
    let (seeds, tables) = if cfg!(miri) { (3, 20) } else { (400, 200) };
    for seed in 1..=seeds {
        smallins_lockstep(seed, tables);
    }
}

/// Appending 1.. n elements: the sizes the array part takes, the bytes accounted and the length hint are the reference's.
#[test]
fn append_growth_sizes_and_bytes() {
    let mut h = Heap::new(1).unwrap();
    let t = h.new_table().unwrap();
    let base = h.total_bytes();
    let mut sizes = Vec::new();
    for i in 1..=70i64 {
        t.set_int(&mut h, i, &Value::int(i)).unwrap();
        sizes.push(t.array_size());
        // accounted: 9 bytes per slot + the 4-byte hint, whatever the physical capacity
        assert_eq!(h.total_bytes() - base, t.array_size() as usize * 9 + 4);
    }
    let expect: Vec<u32> = (1..=70u32).map(|i| i.next_power_of_two()).collect();
    assert_eq!(sizes, expect);
    // shrink back through the small sizes and free: nothing leaks (Heap::drop asserts 0 bytes)
    for na in [33u32, 5, 4, 3, 1, 0] {
        t.resize(&mut h, na, 0).unwrap();
        assert_eq!(
            h.total_bytes() - base,
            if na == 0 { 0 } else { na as usize * 9 + 4 }
        );
    }
}

/// P1: an allocator that logs every block operation (`(alloc?, size, pointer)`), for comparing the allocator traffic of two table builds.
struct LogAlloc {
    inner: crate::alloc::PoolAllocator,
    log: std::rc::Rc<std::cell::RefCell<Vec<(bool, usize, usize)>>>,
}
impl crate::alloc::Allocator for LogAlloc {
    unsafe fn realloc(&mut self, ptr: *mut u8, old: usize, new: usize) -> *mut u8 {
        // SAFETY: forwarded caller contract.
        let p = unsafe { self.inner.realloc(ptr, old, new) };
        if old > 0 {
            self.log.borrow_mut().push((false, old, ptr as usize));
        }
        if new > 0 {
            self.log.borrow_mut().push((true, new, p as usize));
        }
        p
    }
    unsafe fn alloc_block(&mut self, new: usize) -> *mut u8 {
        // SAFETY: forwarded caller contract.
        let p = unsafe { self.inner.alloc_block(new) };
        self.log.borrow_mut().push((true, new, p as usize));
        p
    }
    unsafe fn free_block(&mut self, ptr: *mut u8, old: usize) {
        self.log.borrow_mut().push((false, old, ptr as usize));
        // SAFETY: forwarded caller contract.
        unsafe { self.inner.free_block(ptr, old) }
    }
}

/// `(alloc?, size, block id)` with the blocks numbered in order of first appearance: equal for two builds that make the same allocator
/// calls on blocks in the same pattern (the same block freed that was allocated, the same block reused).
fn log_shape(log: &[(bool, usize, usize)]) -> Vec<(bool, usize, usize)> {
    let mut ids: HashMap<usize, usize> = HashMap::new();
    log.iter()
        .map(|&(a, s, p)| {
            let n = ids.len();
            (a, s, *ids.entry(p).or_insert(n))
        })
        .collect()
}

/// P1 (`newref_presize` + `presize_sim`): `n` (2..8) distinct short-string keys inserted into a fresh table through the interpreter's growth
/// (`set_str`) against the presized build (the first key by `newref_presize`, the others by `set_str` into the free nodes, which is what the
/// trace's inline plans store), on two heaps with the same history: the simulated plans are the plans of the real presized table, the
/// presized table's image is the simulated one, the accounted bytes and the allocator traffic (sizes, order, block reuse) are the growth's,
/// and whenever the simulated image equals the growth's the whole layout (traversal order, border) is the growth's. Two keys always give
/// the growth's image; for more keys the image equality is what the trace compiler checks, and both outcomes occur.
#[test]
fn presize_matches_growth() {
    use crate::table::presize_sim;
    let (seeds, tables): (u64, usize) = if cfg!(miri) { (2, 10) } else { (60, 150) };
    let (mut same, mut differ) = (0usize, 0usize);
    for seed in 1..=seeds {
        let logs: Vec<_> = (0..2)
            .map(|_| std::rc::Rc::new(std::cell::RefCell::new(Vec::new())))
            .collect();
        let mut hs: Vec<Heap> = logs
            .iter()
            .map(|l| {
                Heap::with_allocator(
                    Box::new(LogAlloc {
                        inner: crate::alloc::PoolAllocator::new(),
                        log: l.clone(),
                    }),
                    11,
                )
                .unwrap()
            })
            .collect();
        let names: Vec<String> = (0..48).map(|i| format!("f{seed}_{i}")).collect();
        let strs: Vec<Vec<crate::string::StrRef>> = hs
            .iter_mut()
            .map(|h| {
                names
                    .iter()
                    .map(|s| h.new_str(s.as_bytes()).unwrap())
                    .collect()
            })
            .collect();
        let mut r = Rng(seed.wrapping_mul(0x9E3779B97F4A7C15) | 1);
        for tn in 0..tables {
            let n = 2 + r.below(7) as usize;
            let mut ix: Vec<usize> = Vec::new();
            while ix.len() < n {
                let k = r.below(names.len() as u64) as usize;
                if !ix.contains(&k) {
                    ix.push(k);
                }
            }
            let what = format!("seed {seed} table {tn} n {n}");
            // heap 0: the interpreter's growth; heap 1: the presized build
            let g = hs[0].new_table().unwrap();
            let p = hs[1].new_table().unwrap();
            logs[0].borrow_mut().clear();
            logs[1].borrow_mut().clear();
            let b0 = hs[0].total_bytes();
            let mut flags1 = 0u8;
            for (j, &k) in ix.iter().enumerate() {
                g.set_str(&mut hs[0], strs[0][k], &Value::int(j as i64 + 1))
                    .unwrap();
                if j == 0 {
                    flags1 = g.flags();
                }
            }
            let gbytes = hs[0].total_bytes() - b0;
            let keys1: Vec<_> = ix.iter().map(|&k| strs[1][k]).collect();
            let Some((lsize, plans, img)) = presize_sim(&keys1, flags1) else {
                assert!(n > 2, "{what}: two keys always simulate");
                continue;
            };
            let b1 = hs[1].total_bytes();
            let first = p.newref_presize(&mut hs[1], keys1[0], lsize);
            assert!(first.is_some(), "{what}: presize");
            p.set_str(&mut hs[1], keys1[0], &Value::int(1)).unwrap();
            for (j, &k) in keys1.iter().enumerate().skip(1) {
                assert_eq!(
                    p.plan_shortstr_insert(k),
                    Some(plans[j - 1]),
                    "{what}: plan of key {j}"
                );
                p.set_str(&mut hs[1], k, &Value::int(j as i64 + 1)).unwrap();
            }
            let pbytes = hs[1].total_bytes() - b1;
            assert_eq!(gbytes, pbytes, "{what}: accounted bytes");
            assert_eq!(
                log_shape(&logs[0].borrow()),
                log_shape(&logs[1].borrow()),
                "{what}: allocator traffic"
            );
            assert_eq!(p.hash_image(), img, "{what}: presized image");
            // (images hold key addresses: translate the growth's keys of heap 0 to the same strings of heap 1)
            let mut gi = g.hash_image();
            for e in gi.0.iter_mut() {
                if let Some(pos) = strs[0]
                    .iter()
                    .position(|s| s.as_ptr() as usize as u64 == e.1)
                {
                    e.1 = strs[1][pos].as_ptr() as usize as u64;
                }
            }
            if gi == img {
                same += 1;
                assert_eq!(
                    fingerprint(p, &hs[1]).5,
                    fingerprint(g, &hs[0]).5,
                    "{what}: order"
                );
                assert_eq!(p.len(&hs[1]), g.len(&hs[0]), "{what}: border");
            } else {
                assert!(n > 2, "{what}: two keys always give the growth's image");
                differ += 1;
            }
        }
    }
    assert!(
        same > 0 && (cfg!(miri) || differ > 0),
        "same {same} differ {differ}"
    );
}

/// P1: `newref_presize` under a memory limit makes the interpreter's checks: under a limit the final vector does not fit under it does
/// nothing (the table stays empty, the accounted bytes are back where they were) and the interpreter's growth fails under it too; without a
/// limit it presizes to the growth's bytes. A non-empty table and sizes outside 1..=3 are refused.
#[test]
fn presize_memory_limit_and_refusals() {
    let mut h = Heap::new(3).unwrap();
    let keys: Vec<_> = (0..8)
        .map(|i| h.new_str(format!("m{i}").as_bytes()).unwrap())
        .collect();
    let g = h.new_table().unwrap();
    let base = h.total_bytes();
    for (j, &k) in keys.iter().enumerate() {
        g.set_str(&mut h, k, &Value::int(j as i64)).unwrap();
    }
    let full = h.total_bytes() - base;
    let t = h.new_table().unwrap();
    let before = h.total_bytes();
    h.mem.set_limit(before + full - 1);
    assert_eq!(t.newref_presize(&mut h, keys[0], 3), None);
    assert_eq!(h.total_bytes(), before);
    assert_eq!(t.hash_size(), 0);
    let u = h.new_table().unwrap();
    let failed = keys
        .iter()
        .enumerate()
        .any(|(j, &k)| u.set_str(&mut h, k, &Value::int(j as i64)).is_err());
    assert!(failed);
    h.mem.set_limit(usize::MAX);
    let before = h.total_bytes();
    let at = t.newref_presize(&mut h, keys[0], 3);
    assert_eq!(at, t.short_str_node(keys[0]));
    assert!(at.is_some());
    assert_eq!(t.lsizenode(), 3);
    assert_eq!(h.total_bytes() - before, full);
    assert_eq!(t.newref_presize(&mut h, keys[1], 3), None);
    let a = h.new_table().unwrap();
    a.set_int(&mut h, 1, &Value::int(1)).unwrap();
    assert_eq!(a.newref_presize(&mut h, keys[1], 1), None);
    let b = h.new_table().unwrap();
    assert_eq!(b.newref_presize(&mut h, keys[1], 0), None);
    assert_eq!(b.newref_presize(&mut h, keys[1], 4), None);
}

// ---------------------------------------------------------------------------------------------
// T1 (docs/JIT_TRACE.md section 111A-T): co-allocated small tables against the two-step construction
// ---------------------------------------------------------------------------------------------

/// One random op sequence on a co-allocated table and on one built by `new_table` + `resize(0, nh)`: equal layouts (node vector with
/// chain links and `lastfree`, traversal order, border), equal results and equal accounted bytes after every op, through the first
/// rehash (the inline part moves out) and explicit resizes (to no hash part, with an array part).
fn coalloc_lockstep(seed: u64, ops: usize) {
    let mut h = Heap::with_allocator(Box::new(crate::alloc::PoolAllocator::new()), 7).unwrap();
    let all = key_pool(&mut h);
    let mut r = Rng(seed.wrapping_mul(0x9E3779B97F4A7C15) | 1);
    let strs: Vec<Value> = all
        .iter()
        .copied()
        .filter(|v| v.as_string().is_some())
        .collect();
    let pool: Vec<Value> = (0..1 + r.below(12))
        .map(|_| strs[r.below(strs.len() as u64) as usize])
        .collect();
    let fresh = |h: &mut Heap, r: &mut Rng| {
        let nh = 1 + r.below(8) as u32;
        let b0 = h.total_bytes();
        let co = h.new_table_co(nh).expect("co-allocated");
        let b1 = h.total_bytes();
        let plain = h.new_table().unwrap();
        plain.resize(h, 0, nh).unwrap();
        assert_eq!(b1 - b0, h.total_bytes() - b1, "seed {seed}: birth bytes");
        assert_eq!(fingerprint(co, h), fingerprint(plain, h));
        (co, plain)
    };
    let (mut co, mut plain) = fresh(&mut h, &mut r);
    let mut counter = 0i64;
    for step in 0..ops {
        let key = match r.below(8) {
            0 => Value::int(r.below(6) as i64 + 1),
            1 => all[r.below(all.len() as u64) as usize],
            _ => pool[r.below(pool.len() as u64) as usize],
        };
        counter += 1;
        let (val, resize) = match r.below(12) {
            0..=1 => (Value::NIL, None),
            2 => (
                Value::int(counter),
                Some((r.below(5) as u32, r.below(9) as u32)),
            ),
            _ => (Value::int(counter), None),
        };
        let mut res = [Ok(()), Ok(())];
        let mut dbytes = [0usize; 2];
        for (j, t) in [co, plain].into_iter().enumerate() {
            let before = h.total_bytes();
            res[j] = match resize {
                Some((na, nh)) => {
                    let live = fingerprint(t, &h).5.len() as u32;
                    t.resize(&mut h, na, nh.max(live))
                }
                None => t.set(&mut h, &key, &val),
            };
            dbytes[j] = h.total_bytes().wrapping_sub(before);
        }
        assert_eq!(res[0], res[1], "seed {seed} step {step}");
        assert_eq!(
            dbytes[0], dbytes[1],
            "seed {seed} step {step}: accounted bytes"
        );
        assert_eq!(
            fingerprint(co, &h),
            fingerprint(plain, &h),
            "seed {seed} step {step}: layout"
        );
        // SAFETY: live tables.
        assert_eq!(unsafe { (*co.as_ptr()).byte_size() }, unsafe {
            (*plain.as_ptr()).byte_size()
        });
        if step % 23 == 22 {
            (co, plain) = fresh(&mut h, &mut r);
        }
    }
    // (`Heap::drop` frees every table and asserts that no accounted byte is left)
}

/// The tests that change the process-wide T1 knob run one at a time.
static COALLOC_KNOB: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn coalloc_matches_two_step() {
    let _g = COALLOC_KNOB.lock().unwrap_or_else(|e| e.into_inner());
    let old = crate::table::coalloc();
    crate::table::set_coalloc(crate::table::COALLOC_MAX);
    let (seeds, ops) = if cfg!(miri) { (3, 60) } else { (600, 200) };
    for seed in 1..=seeds {
        coalloc_lockstep(seed, ops);
    }
    crate::table::set_coalloc(old);
}

/// T1 refusals: the knob's range, an allocator that is not the pool, a block beyond the memory limit (the caller's two-step path then
/// fails exactly where the reference fails).
#[test]
fn coalloc_refusals() {
    let _g = COALLOC_KNOB.lock().unwrap_or_else(|e| e.into_inner());
    let old = crate::table::coalloc();
    crate::table::set_coalloc(3);
    {
        let mut h = Heap::with_allocator(Box::new(crate::alloc::PoolAllocator::new()), 1).unwrap();
        assert!(h.new_table_co(0).is_none());
        assert!(h.new_table_co(4).is_some());
        assert!(h.new_table_co(5).is_none(), "8 nodes are outside knob 3");
        let before = h.total_bytes();
        // (5.4 counts the `lastfree` word of every hash part)
        let want = 48 + 4 * 24 + if cfg!(rustynail_lua54) { 8 } else { 0 };
        h.mem.set_limit(before + want - 1);
        assert!(h.new_table_co(4).is_none());
        assert_eq!(
            h.total_bytes(),
            before,
            "a refused block leaves nothing behind"
        );
        h.mem.set_limit(before + want);
        assert!(h.new_table_co(4).is_some());
        h.mem.set_limit(usize::MAX);
    }
    {
        let log = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let a = LogAlloc {
            inner: crate::alloc::PoolAllocator::new(),
            log: log.clone(),
        };
        let mut h = Heap::with_allocator(Box::new(a), 1).unwrap();
        assert!(
            h.new_table_co(4).is_none(),
            "a foreign allocator sees the reference's blocks"
        );
    }
    crate::table::set_coalloc(old);
}

/// T6: a table stamped out of a [`crate::table::TableTemplate`] is the table the insertions build: node vector, links, `lastfree`,
/// order, flags, accounted bytes; and the refusals.
#[cfg(not(rustynail_lua54))]
#[test]
fn template_matches_insertions() {
    let _g = COALLOC_KNOB.lock().unwrap_or_else(|e| e.into_inner());
    let old = crate::table::coalloc();
    crate::table::set_coalloc(crate::table::COALLOC_MAX);
    let mut h = Heap::with_allocator(Box::new(crate::alloc::PoolAllocator::new()), 3).unwrap();
    let all = key_pool(&mut h);
    let strs: Vec<crate::string::StrRef> = all
        .iter()
        .filter_map(|v| v.as_strref())
        .filter(|s| s.get().len() <= 40)
        .collect();
    let mut r = Rng(0x5EED_1234_5678_9ABD);
    for round in 0..3000 {
        let hsize = 1 + r.below(16) as u32;
        let nk = r.below(u64::from(hsize) + 1) as usize;
        let mut keys: Vec<crate::string::StrRef> = Vec::new();
        while keys.len() < nk {
            let k = strs[r.below(strs.len() as u64) as usize];
            if !keys.iter().any(|j| j.as_ptr() == k.as_ptr()) {
                keys.push(k);
            }
        }
        let vals: Vec<Value> = (0..nk)
            .map(|i| Value::int(round * 100 + i as i64))
            .collect();
        let tpl = crate::table::table_template(&keys, hsize).expect("template");
        assert_eq!(tpl.len(), nk);
        let b0 = h.total_bytes();
        // SAFETY: the keys are live interned strings of `h`.
        let a = unsafe { h.new_table_tpl(&tpl, &vals) }.expect("stamped");
        let b1 = h.total_bytes();
        let b = h.new_table().unwrap();
        b.resize(&mut h, 0, hsize).unwrap();
        for (k, v) in keys.iter().zip(&vals) {
            assert!(b.insert_absent_shortstr(*k, v));
        }
        if nk > 0 {
            b.invalidate_tm_cache();
        }
        assert_eq!(b1 - b0, h.total_bytes() - b1, "round {round}: bytes");
        assert_eq!(fingerprint(a, &h), fingerprint(b, &h), "round {round}");
        assert_eq!(a.flags() & 0x3f, b.flags() & 0x3f, "round {round}: flags");
        // the stamped table grows like any other
        let extra = strs[r.below(strs.len() as u64) as usize];
        for t in [a, b] {
            t.set_str(&mut h, extra, &Value::int(-1)).unwrap();
        }
        assert_eq!(
            fingerprint(a, &h),
            fingerprint(b, &h),
            "round {round}: after a store"
        );
        // refusals: a nil value, the wrong number of values
        if nk > 0 {
            let mut bad = vals.clone();
            bad[0] = Value::NIL;
            // SAFETY: as above.
            assert!(unsafe { h.new_table_tpl(&tpl, &bad) }.is_none());
            // SAFETY: as above.
            assert!(unsafe { h.new_table_tpl(&tpl, &vals[1..]) }.is_none());
        }
    }
    assert!(crate::table::table_template(&[strs[0], strs[0]], 4).is_none());
    assert!(crate::table::table_template(&[strs[0], strs[1], strs[2]], 2).is_none());
    assert!(crate::table::table_template(&[strs[0]], 0).is_none());
    crate::table::set_coalloc(old);
}

// ---------------------------------------------------------------------------------------------
// 172AG-B: `Heap::new_table_arr` against `new_table` + `resize(c, 0)`
// ---------------------------------------------------------------------------------------------

/// The tests that change the process-wide 172AG-B knob run one at a time.
static TABARR_KNOB: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Same layout, same accounted bytes, same behaviour under a random sequence of sets (array fill, growth, hash keys, nil
/// stores), for every array size around the spare-capacity cases.
#[test]
fn new_table_arr_matches_two_step() {
    let _g = TABARR_KNOB.lock().unwrap_or_else(|e| e.into_inner());
    // (level 2, 182AQ: the two blocks popped off the pool's free lists; the lists are filled first by dead tables of the sizes)
    for (pool, level) in [(true, 1u8), (true, 2), (false, 1), (false, 2)] {
        crate::table::set_tabarr_level(level);
        let mut h = if pool {
            Heap::with_allocator(Box::new(crate::alloc::PoolAllocator::new()), 5).unwrap()
        } else {
            Heap::new(5).unwrap()
        };
        if pool {
            for c in (1..=40u32).chain([64, 100]) {
                for _ in 0..4 {
                    h.new_table_arr(c).unwrap();
                }
            }
            h.collect(&mut |_m: &mut crate::gc::Marker| {});
        }
        let all = key_pool(&mut h);
        let mut r = Rng(0x1722_AB00 | 1);
        for c in (1..=40u32).chain([64, 100, 1000, 5000]) {
            let b0 = h.total_bytes();
            let a = h.new_table_arr(c).expect("array table");
            let b1 = h.total_bytes();
            let p = h.new_table().unwrap();
            p.resize(&mut h, c, 0).unwrap();
            assert_eq!(b1 - b0, h.total_bytes() - b1, "c {c}: birth bytes");
            assert_eq!(fingerprint(a, &h), fingerprint(p, &h), "c {c}: layout");
            // SAFETY: live tables.
            assert_eq!(unsafe { (*a.as_ptr()).byte_size() }, unsafe {
                (*p.as_ptr()).byte_size()
            });
            for step in 0..(c as usize * 2 + 10).min(120) {
                let key = match r.below(4) {
                    0 => all[r.below(all.len() as u64) as usize],
                    _ => Value::int(1 + r.below(c as u64 + 6) as i64),
                };
                let val = if r.below(6) == 0 {
                    Value::NIL
                } else {
                    Value::int(step as i64)
                };
                let mut d = [0usize; 2];
                let mut res = [Ok(()), Ok(())];
                for (j, t) in [a, p].into_iter().enumerate() {
                    let before = h.total_bytes();
                    res[j] = t.set(&mut h, &key, &val);
                    d[j] = h.total_bytes().wrapping_sub(before);
                }
                assert_eq!(res[0], res[1], "c {c} step {step}");
                assert_eq!(d[0], d[1], "c {c} step {step}: bytes");
                assert_eq!(fingerprint(a, &h), fingerprint(p, &h), "c {c} step {step}");
            }
        }
    }
}

/// Refusals: knob off, size 0 or beyond the array limit, and a memory limit one byte short of the two blocks (nothing is left
/// behind: the caller's long path then fails the way the reference does).
#[test]
fn new_table_arr_refusals() {
    let _g = TABARR_KNOB.lock().unwrap_or_else(|e| e.into_inner());
    let mut h = Heap::with_allocator(Box::new(crate::alloc::PoolAllocator::new()), 1).unwrap();
    crate::table::set_tabarr_level(0);
    assert!(h.new_table_arr(4).is_none());
    crate::table::set_tabarr_level(crate::table::TABARR_DEFAULT);
    assert!(h.new_table_arr(0).is_none());
    assert!(h.new_table_arr(u32::MAX).is_none());
    let before = h.total_bytes();
    let need = h
        .new_table_arr(3)
        .map(|_| h.total_bytes() - before)
        .unwrap();
    let before = h.total_bytes();
    let count = h.object_count();
    h.mem.set_limit(before + need - 1);
    assert!(h.new_table_arr(3).is_none());
    assert_eq!(
        h.total_bytes(),
        before,
        "a refused table leaves nothing behind"
    );
    assert_eq!(h.object_count(), count);
    h.mem.set_limit(before + need);
    assert!(h.new_table_arr(3).is_some());
    h.mem.set_limit(usize::MAX);
}
